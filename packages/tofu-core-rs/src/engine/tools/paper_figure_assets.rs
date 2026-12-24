//! Visual asset scout + placeholder expander for academic paper figures.
//!
//! Hybrid figures combine vector typography/math/connectors with real visual
//! material. This module:
//! 1. Plans deterministic search queries from the figure brief/category/manuscript.
//! 2. Fetches curated Iconify vector SVGs (expressive/colorful/brand collections
//!    first) and Openverse CC-licensed raster images, normalizes them under
//!    `.tofu/figure_assets/<figure>/`, and optionally generates one zero-text
//!    T2I illustration plate when a pre-authorized standing budget exists.
//! 3. Persists a provenance manifest and a labeled contact sheet PNG so vision
//!    designers can inspect every available option before placing it.
//! 4. Expands `{{ASSET:<workspace-relative-path>}}` placeholders into
//!    self-contained base64 `data:` URIs for rendering (PDF/PPTX), failing closed
//!    on unknown, unsafe, or unsupported paths.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use sha2::{Digest, Sha256};

use tofu_media_studio::motion::cinema::image_ops::{
    normalize_figure_asset_raster, prepare_paper_illustration_png,
};
use tofu_paper::figure_audit_receipt::sha256_file_hex;
use tofu_research::research::figure_assets::{
    format_visual_asset_catalog, plan_visual_asset_queries, FigureVisualAsset,
    FigureVisualAssetManifest, FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA,
};
use tofu_research::research::figure_render::{
    self, FigureInput, FigureMargins, FigureRenderRequest,
};
use tofu_research::research::figures::{self, PalettePreset};

use super::fs_ops::resolve_confined_path;
use super::paper_domain::{http_get_public_bytes, url_encode_query};
use super::paper_figure_workshop::{resolve_autonomous_t2i_budget, run_autonomous_t2i_concept};
use super::paper_studio::{
    now_millis_studio, rel_display, render_single_pdf_png, PaperStudioContext,
};

/// Maximum number of visual assets in one figure manifest. Bounded so the
/// generated contact sheet stays legible and the final self-contained HTML/PDF
/// remains a practical size for Chromium and pdftoppm.
pub(super) const MAX_EMBEDDED_ASSETS: usize = 12;
/// Bounded share of the manifest reserved for Iconify vector icons.
const MAX_ICONIFY_ASSETS: usize = 8;
/// Bounded share of the manifest reserved for Openverse photos.
const MAX_OPENVERSE_ASSETS: usize = 2;
/// Raster assets are downscaled to this longest side before embedding.
const MAX_ASSET_RASTER_SIDE_PX: u32 = 1400;
/// Transport/liveness bound for untrusted image downloads.
const MAX_DOWNLOAD_RASTER_BYTES: usize = 8 * 1024 * 1024;
/// Transport bound for untrusted SVG downloads.
const MAX_DOWNLOAD_SVG_BYTES: usize = 512 * 1024;
/// Transport bound for JSON API metadata responses.
const MAX_DOWNLOAD_META_BYTES: usize = 2 * 1024 * 1024;
/// Safety bound when reading a workspace asset for inline expansion.
const MAX_EMBEDDED_FILE_BYTES: usize = 16 * 1024 * 1024;

const CONTACT_SHEET_WIDTH_MM: f64 = 170.0;
const CONTACT_SHEET_COLS: usize = 3;
const CONTACT_SHEET_ROW_MM: f64 = 34.0;

static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Input to one visual-asset scouting pass.
pub(super) struct FigureAssetScoutRequest<'a> {
    pub workspace: &'a Path,
    pub fig_stem: &'a str,
    pub brief: &'a str,
    pub category: &'a str,
    pub manuscript_excerpt: &'a str,
    pub args: &'a Value,
    pub palette: PalettePreset,
    pub enable_online: bool,
    pub enable_t2i: bool,
}

/// Result of one visual-asset scouting pass.
pub(super) struct FigureAssetScoutOutcome {
    pub manifest: FigureVisualAssetManifest,
    pub catalog: String,
    pub manifest_path: PathBuf,
    pub contact_sheet_png: Option<PathBuf>,
    pub iconify_count: usize,
    pub openverse_count: usize,
    pub t2i_count: usize,
}

/// Fetch/merge visual assets for one figure and generate its contact sheet.
pub(super) fn acquire_figure_visual_assets(
    req: &FigureAssetScoutRequest<'_>,
    ctx: &PaperStudioContext<'_>,
) -> FigureAssetScoutOutcome {
    let asset_dir = ctx
        .workspace
        .join(".tofu")
        .join("figure_assets")
        .join(sanitize_slug(req.fig_stem));
    let _ = fs::create_dir_all(&asset_dir);
    let manifest_path = asset_dir.join("manifest.json");

    let previous = fs::read(&manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<FigureVisualAssetManifest>(&b).ok());

    let mut collector = Collector::new(ctx.workspace.to_path_buf(), asset_dir.clone());
    if let Some(prev) = previous {
        if prev.schema == FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA {
            for asset in prev.assets {
                collector.adopt_existing(asset);
            }
        }
    }

    let explicit_queries = string_list(req.args.get("asset_queries"));
    let explicit_urls = string_list(req.args.get("asset_urls"));
    let explicit_files = string_list(req.args.get("asset_files"));
    let queries = plan_visual_asset_queries(
        req.brief,
        req.category,
        req.manuscript_excerpt,
        &explicit_queries,
    );

    for raw in &explicit_files {
        match load_workspace_asset_file(req.workspace, raw) {
            Ok(Some((bytes, kind, mime, title, dims_hint))) => {
                let asset = FigureVisualAsset {
                    id: String::new(),
                    path: String::new(),
                    kind: kind.to_string(),
                    mime: mime.to_string(),
                    source: "local".to_string(),
                    source_url: None,
                    title: Some(title.clone()),
                    author: None,
                    license: Some("workspace-provided".to_string()),
                    query: None,
                    width_px: dims_hint.map(|d| d.0),
                    height_px: dims_hint.map(|d| d.1),
                    sha256: String::new(),
                    alt: format!("workspace asset {title}"),
                };
                match collector.add_bytes(&title_slug(&title), &bytes, asset) {
                    Ok(_) => {}
                    Err(err) => collector.note(format!("asset_files '{raw}' skipped: {err}")),
                }
            }
            Ok(None) => collector.note(format!(
                "asset_files '{raw}' skipped: file is missing or has unsupported extension"
            )),
            Err(err) => collector.note(format!("asset_files '{raw}' skipped: {err}")),
        }
    }

    for raw_url in &explicit_urls {
        let url = raw_url.trim();
        if url.is_empty() {
            continue;
        }
        match fetch_asset_bytes(url) {
            Ok(FetchedBytes::Svg(svg)) => {
                let dims = svg_viewbox_dims(&svg).unwrap_or((128, 128));
                let template = FigureVisualAsset {
                    id: String::new(),
                    path: String::new(),
                    kind: "icon_svg".to_string(),
                    mime: "image/svg+xml".to_string(),
                    source: "url".to_string(),
                    source_url: Some(url.to_string()),
                    title: Some(url_last_segment(url)),
                    author: None,
                    license: Some("see source URL".to_string()),
                    query: None,
                    width_px: Some(dims.0),
                    height_px: Some(dims.1),
                    sha256: String::new(),
                    alt: format!("SVG asset from {url}"),
                };
                if let Err(err) = collector.store_svg("url", &svg, template, dims) {
                    collector.note(format!("asset_urls '{url}' skipped: {err}"));
                }
            }
            Ok(FetchedBytes::Raster(bytes)) => {
                let title = url_last_segment(url);
                let template = FigureVisualAsset {
                    id: String::new(),
                    path: String::new(),
                    kind: "web_image".to_string(),
                    mime: "image/png".to_string(),
                    source: "url".to_string(),
                    source_url: Some(url.to_string()),
                    title: Some(title.clone()),
                    author: None,
                    license: Some("see source URL".to_string()),
                    query: None,
                    width_px: None,
                    height_px: None,
                    sha256: String::new(),
                    alt: format!("image asset from {url}"),
                };
                if let Err(err) = collector.store_raster("url", &bytes, template) {
                    collector.note(format!("asset_urls '{url}' skipped: {err}"));
                }
            }
            Err(err) => collector.note(format!("asset_urls '{url}' skipped: {err}")),
        }
    }

    let mut iconify_count = 0usize;
    let mut openverse_count = 0usize;
    let mut t2i_count = 0usize;

    if req.enable_online {
        iconify_count = scout_iconify(&mut collector, &queries);
        openverse_count = scout_openverse(&mut collector, &queries);
    }

    if req.enable_t2i && ctx.media_provider.is_some() && collector.has_capacity() {
        match acquire_t2i_plate(&mut collector, req, ctx) {
            Ok(true) => t2i_count = 1,
            Ok(false) => {}
            Err(err) => collector.note(format!("t2i plate skipped: {err}")),
        }
    }

    let mut manifest = FigureVisualAssetManifest {
        schema: FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA.to_string(),
        queries,
        assets: collector.assets,
        notes: collector.notes,
    };
    for (idx, asset) in manifest.assets.iter_mut().enumerate() {
        asset.id = format!("a{}", idx + 1);
    }

    let contact_sheet_png = render_asset_contact_sheet(ctx.workspace, &asset_dir, &manifest.assets);
    if contact_sheet_png.is_none() && !manifest.assets.is_empty() {
        manifest.notes.push(
            "contact sheet preview unavailable (vision models can still use the asset catalog)"
                .to_string(),
        );
    }

    let manifest_json =
        serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_string());
    let _ = write_atomic(&manifest_path, manifest_json.as_bytes());

    let catalog = format_visual_asset_catalog(&manifest.assets);
    FigureAssetScoutOutcome {
        manifest,
        catalog,
        manifest_path,
        contact_sheet_png,
        iconify_count,
        openverse_count,
        t2i_count,
    }
}

/// Expand every `{{ASSET:<workspace-relative-path>}}` placeholder in `source`
/// into a self-contained base64 `data:` URI. Fails closed on unknown or unsafe
/// paths so placeholders never leak into rendered figures.
pub fn expand_workspace_asset_placeholders(
    workspace: &Path,
    source: &str,
) -> Result<(String, usize), String> {
    expand_assets(workspace, source, None)
}

/// Authoring models may only embed the exact, hash-checked assets they were shown.
/// A vector-only track receives an empty catalog, not unrestricted file access.
pub(super) fn expand_candidate_assets(
    workspace: &Path,
    source: &str,
    catalog: &[FigureVisualAsset],
) -> Result<String, String> {
    if source.to_ascii_lowercase().contains("data:image/") {
        return Err("candidate images must use catalog {{ASSET:...}} references".into());
    }
    expand_assets(workspace, source, Some(catalog)).map(|(html, _)| html)
}

fn expand_assets(
    workspace: &Path,
    source: &str,
    catalog: Option<&[FigureVisualAsset]>,
) -> Result<(String, usize), String> {
    if !source.contains("{{ASSET:") {
        return Ok((source.to_string(), 0));
    }
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    let mut expanded = 0usize;
    while let Some(start) = rest.find("{{ASSET:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "{{ASSET:".len()..];
        let Some(end) = after.find("}}") else {
            return Err("unterminated {{ASSET:...}} placeholder".to_string());
        };
        let raw_path = after[..end].trim();
        if raw_path.is_empty() {
            return Err("empty {{ASSET:}} placeholder".to_string());
        }
        if raw_path.contains("..") || raw_path.starts_with('/') || raw_path.contains('\\') {
            return Err(format!("unsafe {{ASSET:{raw_path}}} path"));
        }
        let expected = catalog
            .map(|assets| {
                assets
                    .iter()
                    .find(|a| a.path == raw_path)
                    .ok_or_else(|| format!("asset not in figure catalog: {raw_path}"))
            })
            .transpose()?;
        let abs = resolve_confined_path(workspace, raw_path)?;
        let meta = fs::metadata(&abs).map_err(|e| format!("cannot inspect {raw_path}: {e}"))?;
        if !meta.is_file() || meta.len() > MAX_EMBEDDED_FILE_BYTES as u64 {
            return Err(format!("not a bounded visual asset: {raw_path}"));
        }
        let bytes = fs::read(&abs)
            .map_err(|e| format!("visual asset '{{{{ASSET:{raw_path}}}}}' is not readable: {e}"))?;
        if bytes.len() > MAX_EMBEDDED_FILE_BYTES {
            return Err(format!(
                "visual asset '{{{{ASSET:{raw_path}}}}}' exceeds the inline embedding bound"
            ));
        }
        if expected.is_some_and(|asset| asset.sha256 != hex_sha256(&bytes)) {
            return Err(format!("visual asset changed since scouting: {raw_path}"));
        }
        let lower = raw_path.to_ascii_lowercase();
        if lower.ends_with(".svg") {
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("visual asset '{{{{ASSET:{raw_path}}}}}' is not UTF-8 SVG"))?;
            let clean = sanitize_svg_markup(text)?;
            out.push_str("data:image/svg+xml;base64,");
            out.push_str(&STANDARD.encode(clean.as_bytes()));
        } else {
            let mime = if lower.ends_with(".png") {
                "image/png"
            } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                "image/jpeg"
            } else {
                return Err(format!(
                    "unsupported visual asset extension in '{{{{ASSET:{raw_path}}}}}' (use .svg, .png, .jpg, or .jpeg)"
                ));
            };
            if sniff_raster_mime(&bytes) != Some(mime) {
                return Err(format!(
                    "image content does not match its extension: {raw_path}"
                ));
            }
            out.push_str("data:");
            out.push_str(mime);
            out.push_str(";base64,");
            out.push_str(&STANDARD.encode(&bytes));
        }
        expanded += 1;
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok((out, expanded))
}

/// True when `source` references a generated T2I illustration plate through a
/// `{{ASSET:...}}` placeholder (all generated plates are stored with a
/// `t2i_<sha>` file stem by [`Collector::store_raster`]). Curated Iconify,
/// Openverse, and workspace assets do not match.
pub(super) fn source_references_generated_t2i(source: &str) -> bool {
    let mut rest = source;
    while let Some(start) = rest.find("{{ASSET:") {
        let after = &rest[start + "{{ASSET:".len()..];
        let Some(end) = after.find("}}") else {
            break;
        };
        let raw = after[..end].trim();
        let stem = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
        if stem.starts_with("t2i_") {
            return true;
        }
        rest = &after[end + 2..];
    }
    false
}

/// Strip dangerous/active content from an SVG document before embedding it.
/// Allows standard `xmlns` URLs, internal `#id` references and data URIs.
pub(super) fn sanitize_svg_markup(svg: &str) -> Result<String, String> {
    let lower = svg.to_ascii_lowercase();
    if !lower.contains("<svg") {
        return Err("SVG asset does not contain an <svg> element".to_string());
    }
    const BANNED: &[&str] = &[
        "<script",
        "<foreignobject",
        "<iframe",
        "<object",
        "<embed",
        "<!entity",
        "javascript:",
        "data:text/html",
        "onload=",
        "onerror=",
        "onclick=",
        "onmouseover=",
        "onpointerover=",
        "onfocus=",
        "onbegin=",
        "href=\"http",
        "href='http",
        "href=\"//",
        "href='//",
        "xlink:href=\"http",
        "xlink:href='http",
        "xlink:href=\"//",
        "xlink:href='//",
    ];
    if let Some(hit) = BANNED.iter().find(|pat| lower.contains(**pat)) {
        return Err(format!(
            "SVG asset contains forbidden active/external content ({hit})"
        ));
    }
    Ok(svg.to_string())
}

/// Deterministic search-and-fetch pass over Iconify for colorful/illustrative
/// and domain-specific vector icons.
fn scout_iconify(collector: &mut Collector, queries: &[String]) -> usize {
    const PER_QUERY_TARGET: usize = 2;
    const SEARCH_LIMIT: usize = 32;
    let mut added = 0usize;
    let mut per_query: usize;

    for query in queries {
        if added >= MAX_ICONIFY_ASSETS || !collector.has_capacity() {
            break;
        }
        let search_url = format!(
            "https://api.iconify.design/search?query={}&limit={SEARCH_LIMIT}",
            url_encode_query(query)
        );
        let search_json = match http_get_public_bytes(&search_url, MAX_DOWNLOAD_META_BYTES)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            Some(v) => v,
            None => {
                collector.note(format!("iconify search failed for query '{query}'"));
                continue;
            }
        };
        let mut candidates: Vec<String> = search_json["icons"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidates.sort_by(|a, b| {
            let pa = iconify_icon_priority(a);
            let pb = iconify_icon_priority(b);
            pa.cmp(&pb).then_with(|| a.cmp(b))
        });
        per_query = 0;
        for icon in candidates {
            if per_query >= PER_QUERY_TARGET
                || added >= MAX_ICONIFY_ASSETS
                || !collector.has_capacity()
            {
                break;
            }
            let Some((prefix, name)) = icon.split_once(':') else {
                continue;
            };
            if !is_safe_icon_segment(prefix) || !is_safe_icon_segment(name) {
                continue;
            }
            let svg_url = format!("https://api.iconify.design/{prefix}/{name}.svg");
            let Ok(bytes) = http_get_public_bytes(&svg_url, MAX_DOWNLOAD_SVG_BYTES) else {
                continue;
            };
            let Ok(svg) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let dims = svg_viewbox_dims(svg).unwrap_or((128, 128));
            let template = FigureVisualAsset {
                id: String::new(),
                path: String::new(),
                kind: "icon_svg".to_string(),
                mime: "image/svg+xml".to_string(),
                source: "iconify".to_string(),
                source_url: Some(svg_url),
                title: Some(format!("{name} ({prefix})")),
                author: None,
                license: Some(iconify_license_label(prefix)),
                query: Some(query.clone()),
                width_px: Some(dims.0),
                height_px: Some(dims.1),
                sha256: String::new(),
                alt: format!("{name} icon from {prefix} for '{query}'"),
            };
            match collector.store_svg(&format!("icon_{prefix}_{name}"), svg, template, dims) {
                Ok(true) => {
                    added += 1;
                    per_query += 1;
                }
                Ok(false) => {}
                Err(err) => collector.note(format!("iconify icon '{icon}' skipped: {err}")),
            }
        }
    }
    added
}

/// Deterministic search-and-fetch pass over Openverse for CC-licensed photos.
fn scout_openverse(collector: &mut Collector, queries: &[String]) -> usize {
    const PAGE_SIZE: usize = 4;
    let mut added = 0usize;
    for query in queries {
        if added >= MAX_OPENVERSE_ASSETS || !collector.has_capacity() {
            break;
        }
        // Openverse's browsable API can return HTTP 200 with HTML for this endpoint.
        let search_url = format!(
            "https://api.openverse.org/v1/images/?q={}&page_size={PAGE_SIZE}&license_type=commercial&mature=false&format=json",
            url_encode_query(query)
        );
        let bytes = match http_get_public_bytes(&search_url, MAX_DOWNLOAD_META_BYTES) {
            Ok(bytes) => bytes,
            Err(err) => {
                collector.note(format!(
                    "openverse search failed for query '{query}': {err}"
                ));
                continue;
            }
        };
        let Ok(search_json) = serde_json::from_slice::<Value>(&bytes) else {
            collector.note(format!("openverse returned non-JSON for query '{query}'"));
            continue;
        };
        let Some(results) = search_json["results"].as_array() else {
            collector.note(format!(
                "openverse response missing results for query '{query}'"
            ));
            continue;
        };
        let mut query_added = false;
        for item in results {
            if !collector.has_capacity() {
                break;
            }
            let Some(license) = openverse_license_label(item) else {
                continue;
            };
            if !matches!(
                item["license"].as_str(),
                Some("by" | "by-sa" | "cc0" | "pdm")
            ) {
                continue;
            }
            let mime = item["mime_type"].as_str().unwrap_or("");
            if !mime.is_empty() && !matches!(mime, "image/jpeg" | "image/jpg" | "image/png") {
                continue;
            }
            let download_url = item["thumbnail"]
                .as_str()
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .or_else(|| {
                    item["url"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                });
            let Some(download_url) = download_url else {
                continue;
            };
            let Ok(FetchedBytes::Raster(bytes)) = fetch_asset_bytes(download_url) else {
                continue;
            };
            let title = item["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(query.as_str())
                .to_string();
            let author = item["creator"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let landing = item["foreign_landing_url"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| item["url"].as_str());
            let template = FigureVisualAsset {
                id: String::new(),
                path: String::new(),
                kind: "web_image".to_string(),
                mime: "image/png".to_string(),
                source: "openverse".to_string(),
                source_url: landing.map(str::to_string),
                title: Some(title.clone()),
                author: author.clone(),
                license: Some(license),
                query: Some(query.clone()),
                width_px: None,
                height_px: None,
                sha256: String::new(),
                alt: match &author {
                    Some(a) => format!("{title} by {a}"),
                    None => title.clone(),
                },
            };
            match collector.store_raster("photo", &bytes, template) {
                Ok(true) => {
                    added += 1;
                    query_added = true;
                    break;
                }
                Ok(false) => {}
                Err(err) => {
                    collector.note(format!("openverse result for '{query}' skipped: {err}"))
                }
            }
        }
        if !query_added && results.is_empty() {
            collector.note(format!("openverse returned no results for query '{query}'"));
        }
    }
    added
}

/// Optionally generate one zero-text illustration plate using the standing
/// pre-authorized figure T2I budget. Never prompts the human for approval.
fn acquire_t2i_plate(
    collector: &mut Collector,
    req: &FigureAssetScoutRequest<'_>,
    ctx: &PaperStudioContext<'_>,
) -> Result<bool, String> {
    let Some((cap_usd, ledger_dir)) = resolve_autonomous_t2i_budget(ctx, req.args) else {
        return Err(
            "no standing pre-authorized T2I budget (set autonomous_t2i_budget_usd or the standing figure budget file)"
                .to_string(),
        );
    };
    let subject = format!(
        "{} ({})",
        truncate_chars(req.brief.trim(), 140),
        req.category
    );
    let metaphor = truncate_chars(req.brief.trim(), 900);
    let prompt = figures::build_t2i_illustration_prompt(
        &subject,
        &metaphor,
        req.palette,
        Some("editorial_vector"),
    );
    let ts = now_millis_studio();
    let raw_path = collector.asset_dir.join(format!("_t2i_raw_{ts}.png"));
    let generated =
        run_autonomous_t2i_concept(ctx, &ledger_dir, cap_usd, &prompt, &raw_path, &[], "4:3")?;
    let trimmed_path = collector.asset_dir.join(format!("_t2i_trim_{ts}.png"));
    let source_path = if prepare_paper_illustration_png(&generated, &trimmed_path, 16, true).is_ok()
    {
        trimmed_path.clone()
    } else {
        generated.clone()
    };
    let bytes = fs::read(&source_path)
        .map_err(|e| format!("failed to read generated T2I illustration: {e}"))?;
    let template = FigureVisualAsset {
        id: String::new(),
        path: String::new(),
        kind: "generated_illustration".to_string(),
        mime: "image/png".to_string(),
        source: "t2i".to_string(),
        source_url: None,
        title: Some(format!("Generated concept plate ({})", req.category)),
        author: None,
        license: Some("AI-generated (configured media model)".to_string()),
        query: Some("t2i concept illustration".to_string()),
        width_px: None,
        height_px: None,
        sha256: String::new(),
        alt: format!("Editorial scientific illustration of {subject}"),
    };
    let result = collector.store_raster("t2i", &bytes, template);
    let _ = fs::remove_file(&raw_path);
    let _ = fs::remove_file(&trimmed_path);
    if generated != raw_path {
        let _ = fs::remove_file(&generated);
    }
    result
}

struct Collector {
    workspace: PathBuf,
    asset_dir: PathBuf,
    assets: Vec<FigureVisualAsset>,
    seen_sha: HashSet<String>,
    notes: Vec<String>,
}

impl Collector {
    fn new(workspace: PathBuf, asset_dir: PathBuf) -> Self {
        Self {
            workspace,
            asset_dir,
            assets: Vec::new(),
            seen_sha: HashSet::new(),
            notes: Vec::new(),
        }
    }

    fn has_capacity(&self) -> bool {
        self.assets.len() < MAX_EMBEDDED_ASSETS
    }

    fn note(&mut self, message: String) {
        if !self.notes.contains(&message) {
            self.notes.push(message);
        }
    }

    fn rel(&self, path: &Path) -> String {
        rel_display(&self.workspace, path)
    }

    fn adopt_existing(&mut self, mut asset: FigureVisualAsset) {
        if !self.has_capacity() {
            return;
        }
        let raw = asset.path.trim().to_string();
        if raw.is_empty() || raw.contains("..") || raw.starts_with('/') || raw.contains('\\') {
            return;
        }
        let Ok(abs) = resolve_confined_path(&self.workspace, &raw) else {
            return;
        };
        if !abs.is_file() {
            return;
        }
        let Some(sha) = sha256_file_hex(&abs) else {
            return;
        };
        if sha != asset.sha256 || !self.seen_sha.insert(sha.clone()) {
            return;
        }
        asset.path = raw;
        asset.sha256 = sha;
        self.assets.push(asset);
    }

    fn push_asset(&mut self, mut asset: FigureVisualAsset, sha: &str) -> bool {
        if !self.has_capacity() || !self.seen_sha.insert(sha.to_string()) {
            return false;
        }
        asset.sha256 = sha.to_string();
        self.assets.push(asset);
        true
    }

    fn add_bytes(
        &mut self,
        prefix: &str,
        bytes: &[u8],
        asset: FigureVisualAsset,
    ) -> Result<bool, String> {
        if !self.has_capacity() {
            self.note("asset manifest full; additional asset skipped".to_string());
            return Ok(false);
        }
        if let Some(svg) = bytes_as_svg(bytes) {
            let dims = svg_viewbox_dims(svg).unwrap_or((128, 128));
            return self.store_svg(prefix, svg, asset, dims);
        }
        if sniff_raster_mime(bytes).is_some() {
            return self.store_raster(prefix, bytes, asset);
        }
        Err("unrecognized binary (not PNG/JPEG/SVG)".to_string())
    }

    fn store_svg(
        &mut self,
        prefix: &str,
        raw_svg: &str,
        mut asset: FigureVisualAsset,
        dims: (u32, u32),
    ) -> Result<bool, String> {
        if !self.has_capacity() {
            self.note("asset manifest full; additional SVG skipped".to_string());
            return Ok(false);
        }
        let clean = sanitize_svg_markup(raw_svg)?;
        let bytes = clean.as_bytes();
        let sha = hex_sha256(bytes);
        if self.seen_sha.contains(&sha) {
            return Ok(false);
        }
        let file_name = format!("{}_{}.svg", title_slug(prefix), &sha[..12]);
        let final_path = self.asset_dir.join(file_name);
        if sha256_file_hex(&final_path).as_deref() != Some(&sha) {
            write_atomic(&final_path, bytes)?;
        }
        asset.path = self.rel(&final_path);
        asset.mime = "image/svg+xml".to_string();
        asset.width_px = Some(dims.0);
        asset.height_px = Some(dims.1);
        Ok(self.push_asset(asset, &sha))
    }

    fn store_raster(
        &mut self,
        prefix: &str,
        raw_bytes: &[u8],
        mut asset: FigureVisualAsset,
    ) -> Result<bool, String> {
        if !self.has_capacity() {
            self.note("asset manifest full; additional raster asset skipped".to_string());
            return Ok(false);
        }
        let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let tmp = self.asset_dir.join(format!("_tmp_{seq}.png"));
        let (w, h) = normalize_figure_asset_raster(raw_bytes, &tmp, MAX_ASSET_RASTER_SIDE_PX)
            .map_err(|e| e.to_string())?;
        let stored = match fs::read(&tmp) {
            Ok(b) => b,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("failed reading normalized asset: {e}"));
            }
        };
        let sha = hex_sha256(&stored);
        if self.seen_sha.contains(&sha) {
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        }
        let file_name = format!("{}_{}.png", title_slug(prefix), &sha[..12]);
        let final_path = self.asset_dir.join(file_name);
        if sha256_file_hex(&final_path).as_deref() == Some(&sha) {
            let _ = fs::remove_file(&tmp);
        } else {
            fs::rename(&tmp, &final_path)
                .map_err(|e| format!("failed storing raster asset: {e}"))?;
        }
        asset.path = self.rel(&final_path);
        asset.mime = "image/png".to_string();
        asset.width_px = Some(w);
        asset.height_px = Some(h);
        Ok(self.push_asset(asset, &sha))
    }
}

enum FetchedBytes {
    Svg(String),
    Raster(Vec<u8>),
}

fn fetch_asset_bytes(url: &str) -> Result<FetchedBytes, String> {
    let bytes = http_get_public_bytes(url, MAX_DOWNLOAD_RASTER_BYTES).map_err(|e| e.to_string())?;
    if let Some(svg) = bytes_as_svg(&bytes) {
        if bytes.len() > MAX_DOWNLOAD_SVG_BYTES {
            return Err(format!(
                "SVG response exceeds {MAX_DOWNLOAD_SVG_BYTES} bytes"
            ));
        }
        return Ok(FetchedBytes::Svg(svg.to_string()));
    }
    if sniff_raster_mime(&bytes).is_some() {
        return Ok(FetchedBytes::Raster(bytes));
    }
    Err("downloaded content is not PNG, JPEG, or SVG".to_string())
}

fn bytes_as_svg(bytes: &[u8]) -> Option<&str> {
    let head_len = bytes.len().min(4096);
    let head = std::str::from_utf8(&bytes[..head_len]).ok()?;
    let trimmed = head.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with("<svg") && !trimmed.starts_with("<?xml") {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.to_ascii_lowercase().contains("<svg") {
        Some(text)
    } else {
        None
    }
}

fn sniff_raster_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else {
        None
    }
}

fn load_workspace_asset_file(
    workspace: &Path,
    raw: &str,
) -> Result<
    Option<(
        Vec<u8>,
        &'static str,
        &'static str,
        String,
        Option<(u32, u32)>,
    )>,
    String,
> {
    let abs = resolve_confined_path(workspace, raw)?;
    if !abs.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&abs).map_err(|e| format!("cannot read file: {e}"))?;
    if bytes.len() > MAX_DOWNLOAD_RASTER_BYTES {
        return Err("file exceeds asset download bound".to_string());
    }
    let title = abs
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("asset")
        .to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.ends_with(".svg") {
        let svg =
            bytes_as_svg(&bytes).ok_or_else(|| "file is not a valid SVG document".to_string())?;
        let dims = svg_viewbox_dims(svg).unwrap_or((128, 128));
        return Ok(Some((
            bytes,
            "icon_svg",
            "image/svg+xml",
            title,
            Some(dims),
        )));
    }
    if lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        if sniff_raster_mime(&bytes).is_none() {
            return Err("file content does not match PNG/JPEG extension".to_string());
        }
        let mime = if lower.ends_with(".png") {
            "image/png"
        } else {
            "image/jpeg"
        };
        return Ok(Some((bytes, "local_image", mime, title, None)));
    }
    Ok(None)
}

fn render_asset_contact_sheet(
    workspace: &Path,
    asset_dir: &Path,
    assets: &[FigureVisualAsset],
) -> Option<PathBuf> {
    let contact_png = asset_dir.join("contact_sheet.png");
    if assets.is_empty() {
        let _ = fs::remove_file(&contact_png);
        return None;
    }
    let rows = assets.len().div_ceil(CONTACT_SHEET_COLS);
    let height_mm = 10.0 + rows as f64 * CONTACT_SHEET_ROW_MM + 4.0;
    let mut table_rows = String::new();
    for chunk in assets.chunks(CONTACT_SHEET_COLS) {
        table_rows.push_str("<tr>");
        for asset in chunk {
            let uri = resolve_confined_path(workspace, &asset.path)
                .ok()
                .and_then(|p| file_to_data_uri(&p))
                .unwrap_or_default();
            let image_html = if uri.is_empty() {
                "<div class=\"missing\">unavailable</div>".to_string()
            } else {
                format!(
                    "<img src=\"{}\" alt=\"asset {}\">",
                    uri,
                    escape_html(&asset.id)
                )
            };
            let label = format!("{} · {}", asset.id, asset.kind);
            let alt_short = truncate_words(&asset.alt, 7);
            let _ = write!(
                table_rows,
                "<td class=\"cell\">{image_html}<div class=\"l1\">{}</div><div class=\"l2\">{}</div></td>",
                escape_html(&label),
                escape_html(&alt_short)
            );
        }
        for _ in chunk.len()..CONTACT_SHEET_COLS {
            table_rows.push_str("<td class=\"cell empty\"></td>");
        }
        table_rows.push_str("</tr>");
    }
    let html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
         html,body{{margin:0;padding:0;width:{W}mm;height:{H}mm;background:#FFFFFF;font-family:Inter,'DejaVu Sans',sans-serif;color:#1F2937;overflow:hidden;}}\
         table.sheet{{width:{W}mm;border-collapse:collapse;table-layout:fixed;}}\
         table.sheet td.cell{{border:0.25mm solid #D1D5DB;height:32mm;padding:1.5mm;text-align:center;vertical-align:middle;}}\
         table.sheet td.empty{{border:0.25mm solid #E5E7EB;}}\
         img{{max-width:48mm;max-height:20mm;object-fit:contain;display:block;margin:0 auto 1mm auto;}}\
         .missing{{font-size:8pt;color:#6B7280;height:20mm;line-height:20mm;}}\
         .l1{{font-size:8pt;font-weight:600;line-height:1.15;}}\
         .l2{{font-size:7.5pt;color:#4B5563;line-height:1.15;margin-top:0.6mm;}}\
         </style></head><body><table class=\"sheet\">{table_rows}</table></body></html>",
        W = CONTACT_SHEET_WIDTH_MM,
        H = height_mm,
    );
    let pdf_path = asset_dir.join("_contact_sheet.pdf");
    let request = FigureRenderRequest {
        input: FigureInput::Html { content: html },
        output_path: pdf_path.to_string_lossy().to_string(),
        width_mm: CONTACT_SHEET_WIDTH_MM,
        height_mm: Some(height_mm),
        dpi: Some(160.0),
        scale: None,
        margins_mm: Some(FigureMargins::zero()),
        palette: Some("acl".to_string()),
        font_family: Some("Inter".to_string()),
        base_font_size_pt: Some(9.0),
        min_font_pt: None,
        renderer_path: None,
    };
    if figure_render::render_figure(&request).is_err() {
        let _ = fs::remove_file(&pdf_path);
        return None;
    }
    let png_stem = asset_dir.join("contact_sheet");
    let png = render_single_pdf_png(&pdf_path, &png_stem, 160);
    let _ = fs::remove_file(&pdf_path);
    png
}

fn file_to_data_uri(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_EMBEDDED_FILE_BYTES {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => {
            let text = std::str::from_utf8(&bytes).ok()?;
            let clean = sanitize_svg_markup(text).ok()?;
            Some(format!(
                "data:image/svg+xml;base64,{}",
                STANDARD.encode(clean.as_bytes())
            ))
        }
        "png" => Some(format!("data:image/png;base64,{}", STANDARD.encode(&bytes))),
        "jpg" | "jpeg" => Some(format!(
            "data:image/jpeg;base64,{}",
            STANDARD.encode(&bytes)
        )),
        _ => None,
    }
}

fn svg_viewbox_dims(svg: &str) -> Option<(u32, u32)> {
    for pat in ["viewBox=\"", "viewBox='"] {
        if let Some(idx) = svg.find(pat) {
            let rest = &svg[idx + pat.len()..];
            let quote = pat.chars().last()?;
            if let Some(end) = rest.find(quote) {
                let nums: Vec<f64> = rest[..end]
                    .split(|c: char| c.is_whitespace() || c == ',')
                    .filter_map(|s| s.parse::<f64>().ok())
                    .collect();
                if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                    return Some((
                        nums[2].round().clamp(1.0, 4096.0) as u32,
                        nums[3].round().clamp(1.0, 4096.0) as u32,
                    ));
                }
            }
        }
    }
    None
}

fn iconify_icon_priority(icon: &str) -> (u32, u32) {
    let (prefix, _) = icon.split_once(':').unwrap_or(("", icon));
    const ORDER: &[&str] = &[
        "flat-color-icons",
        "logos",
        "vscode-icons",
        "skill-icons",
        "devicon",
        "noto",
        "twemoji",
        "openmoji",
        "fluent-emoji",
        "fluent-emoji-flat",
        "emojione",
        "fxemoji",
        "streamline-emojis",
        "cryptocurrency-color",
        "flag",
        "mdi",
        "material-symbols",
        "lucide",
        "tabler",
        "ph",
        "solar",
        "carbon",
        "icon-park",
        "bi",
        "simple-icons",
        "fa6-solid",
    ];
    let idx = ORDER
        .iter()
        .position(|p| *p == prefix)
        .unwrap_or(ORDER.len());
    (idx as u32, icon.len() as u32)
}

fn iconify_license_label(prefix: &str) -> String {
    let spdx = match prefix {
        "flat-color-icons" => Some("MIT"),
        "logos" => Some("CC0-1.0"),
        "vscode-icons" | "skill-icons" | "devicon" => Some("MIT"),
        "noto" | "material-symbols" | "carbon" => Some("Apache-2.0"),
        "twemoji" | "emojione" | "fxemoji" => Some("CC-BY-4.0"),
        "openmoji" => Some("CC-BY-SA-4.0"),
        "fluent-emoji" | "fluent-emoji-flat" => Some("MIT"),
        "mdi" => Some("Apache-2.0"),
        "lucide" => Some("ISC"),
        "tabler" | "ph" | "bi" => Some("MIT"),
        "simple-icons" => Some("CC0-1.0"),
        _ => None,
    };
    match spdx {
        Some(license) => format!("{license} (Iconify:{prefix})"),
        None => format!("Iconify:{prefix} (see collection license)"),
    }
}

fn openverse_license_label(item: &Value) -> Option<String> {
    let raw = item["license"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let kind = match raw.to_ascii_lowercase().as_str() {
        "by" => "CC-BY".to_string(),
        "by-sa" => "CC-BY-SA".to_string(),
        "by-nc" => "CC-BY-NC".to_string(),
        "cc0" => "CC0".to_string(),
        "pdm" => "Public Domain Mark".to_string(),
        other => other.to_ascii_uppercase(),
    };
    let version = item["license_version"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut label = match version {
        Some(v) => format!("{kind} {v}"),
        None => kind,
    };
    if let Some(url) = item["license_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = write!(label, " ({url})");
    }
    Some(label)
}

fn is_safe_icon_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "figure_assets".to_string()
    } else {
        trimmed
    }
}

fn title_slug(raw: &str) -> String {
    let slug = sanitize_slug(raw);
    if slug == "figure_assets" {
        "asset".to_string()
    } else {
        slug
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut out: String = raw.chars().take(max_chars).collect();
    if raw.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn truncate_words(raw: &str, max_words: usize) -> String {
    let words: Vec<&str> = raw.split_whitespace().take(max_words).collect();
    words.join(" ")
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn url_last_segment(url: &str) -> String {
    let trimmed = url.split(['?', '#']).next().unwrap_or(url);
    let last = trimmed
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("asset");
    let stem = last.rsplit_once('.').map(|(s, _)| s).unwrap_or(last);
    if stem.trim().is_empty() {
        "asset".to_string()
    } else {
        truncate_chars(stem, 48)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{seq}"));
    fs::write(&tmp, bytes).map_err(|e| format!("write temp file failed: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename temp file failed: {e}")
    })
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_sanitizer_allows_xmlns_but_rejects_script_and_external_href() {
        let ok = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 24 24"><path d="M0 0h24"/></svg>"#;
        assert!(sanitize_svg_markup(ok).is_ok());
        assert!(sanitize_svg_markup("<svg><script>alert(1)</script></svg>").is_err());
        assert!(sanitize_svg_markup(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><image href=\"https://example.com/a.png\"/></svg>"
        )
        .is_err());
        assert!(sanitize_svg_markup("<svg onload=\"alert(1)\"></svg>").is_err());
        assert!(sanitize_svg_markup("<div>not svg</div>").is_err());
    }

    #[test]
    fn viewbox_dims_parses_iconify_svg() {
        let svg = r#"<svg width="1em" height="1em" viewBox="0 0 24 24"><path d="M0 0"/></svg>"#;
        assert_eq!(svg_viewbox_dims(svg), Some((24, 24)));
        let single = r#"<svg viewBox='0 0 512 256'></svg>"#;
        assert_eq!(svg_viewbox_dims(single), Some((512, 256)));
        assert_eq!(svg_viewbox_dims("<svg></svg>"), None);
    }

    #[test]
    fn iconify_priority_prefers_colorful_and_brand_collections() {
        let colorful = iconify_icon_priority("flat-color-icons:robot");
        let brand = iconify_icon_priority("logos:python");
        let generic = iconify_icon_priority("mdi:robot");
        let unknown = iconify_icon_priority("some_random:robot");
        assert!(colorful < generic);
        assert!(brand < generic);
        assert!(generic < unknown);
    }

    #[test]
    fn openverse_license_label_formats_cc_fields() {
        let item = serde_json::json!({
            "license": "by",
            "license_version": "4.0",
            "license_url": "https://creativecommons.org/licenses/by/4.0/"
        });
        let label = openverse_license_label(&item).unwrap();
        assert!(label.starts_with("CC-BY 4.0"));
        assert!(label.contains("creativecommons.org"));
        assert!(openverse_license_label(&serde_json::json!({})).is_none());
    }

    #[test]
    fn expander_rejects_unsafe_and_unknown_placeholder_paths() {
        let ws = Path::new("/definitely/not/a/workspace");
        assert!(expand_workspace_asset_placeholders(ws, "{{ASSET:../secret.png}}").is_err());
        assert!(expand_workspace_asset_placeholders(ws, "{{ASSET:/abs/x.png}}").is_err());
        assert!(expand_workspace_asset_placeholders(ws, "{{ASSET:a\\b.png}}").is_err());
        assert!(expand_workspace_asset_placeholders(ws, "{{ASSET:missing.svg}}").is_err());
        assert!(expand_workspace_asset_placeholders(ws, "{{ASSET:unterminated").is_err());
        let (same, n) = expand_workspace_asset_placeholders(ws, "<p>no assets</p>").unwrap();
        assert_eq!(n, 0);
        assert_eq!(same, "<p>no assets</p>");
    }

    #[test]
    fn generated_t2i_placeholder_detection_only_matches_generated_plates() {
        assert!(source_references_generated_t2i(
            "<img src=\"{{ASSET:.tofu/figure_assets/fig1/t2i_abc123.png}}\">"
        ));
        assert!(!source_references_generated_t2i(
            "<img src=\"{{ASSET:.tofu/figure_assets/fig1/iconify_robot.svg}}\">"
        ));
        assert!(!source_references_generated_t2i(
            "<img src=\"{{ASSET:.tofu/figure_assets/fig1/openverse_photo.jpg}}\">"
        ));
        assert!(!source_references_generated_t2i("<p>no placeholders</p>"));
    }

    #[test]
    fn slug_and_title_helpers_stay_safe() {
        assert_eq!(sanitize_slug("Fig 1: Overview/Main"), "fig_1_overview_main");
        assert_eq!(sanitize_slug("///"), "figure_assets");
        assert_eq!(title_slug(""), "asset");
        assert_eq!(truncate_words("a b c d e f g h i", 4), "a b c d");
        assert_eq!(
            url_last_segment("https://x.test/dir/hero_plate.png?v=2"),
            "hero_plate"
        );
    }

    #[test]
    #[ignore = "live Iconify and Openverse search, download and contact sheet"]
    fn find_assets_online_collects_vector_and_licensed_raster() {
        let ws = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "action": "find_assets",
            "out_path": "paper/figures/registry.pdf",
            "asset_queries": ["ship"],
            "t2i_assets": false
        });
        let (out, preview) = crate::engine::tools::paper_studio::run_paper_studio_tool(
            ws.path(),
            1,
            "paper_figure",
            &args,
        )
        .unwrap();
        let result: Value = serde_json::from_str(&out).unwrap();
        assert!(preview.is_some(), "{}", result["notes"]);
        for (source, mime) in [("iconify", "image/svg+xml"), ("openverse", "image/png")] {
            let asset = result["assets"]
                .as_array()
                .unwrap()
                .iter()
                .find(|asset| asset["source"] == source && asset["mime"] == mime)
                .unwrap_or_else(|| panic!("missing {source}: {}", result["notes"]));
            assert!(asset["license"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(asset["source_url"].is_string());
            let bytes = fs::read(ws.path().join(asset["path"].as_str().unwrap())).unwrap();
            assert_eq!(asset["sha256"], hex_sha256(&bytes));
            eprintln!(
                "{source}: {} ({mime}, {} bytes)",
                asset["title"],
                bytes.len()
            );
        }
    }

    #[test]
    fn find_assets_offline_uses_workspace_files_and_composes_contact_sheet() {
        let ws = std::env::temp_dir().join(format!(
            "tofu_assets_offline_{}_{}",
            std::process::id(),
            TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("plates")).unwrap();
        fs::write(
            ws.join("plates/plate.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 40"><rect width="40" height="40" fill="#2563eb"/></svg>"##,
        )
        .unwrap();
        let args = serde_json::json!({
            "action": "find_assets",
            "out_path": "paper/figures/fig1_demo.pdf",
            "category": "method_architecture",
            "brief": "local plate test",
            "offline_assets": true,
            "asset_files": ["plates/plate.svg"]
        });
        let (out, staged) = crate::engine::tools::paper_studio::run_paper_studio_tool(
            &ws,
            1,
            "paper_figure",
            &args,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["asset_count"], 1);
        assert!(staged.is_some(), "contact sheet preview should be staged");
        assert!(ws
            .join(".tofu/figure_assets/fig1_demo/manifest.json")
            .is_file());
        assert!(ws
            .join(".tofu/figure_assets/fig1_demo/contact_sheet.png")
            .is_file());
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn raster_magic_sniffing_rejects_html_error_pages() {
        assert_eq!(
            sniff_raster_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_raster_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_raster_mime(b"<html>403</html>"), None);
    }
}
