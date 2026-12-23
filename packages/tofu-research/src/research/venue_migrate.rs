//! Pure-Rust cross-conference LaTeX template migration & resubmission engine.
//!
//! Single domain authority for safely transferring an existing or rejected
//! manuscript between any CCF-A / ML / NLP / CV conference templates
//! (`ACL`/`ARR`/`EMNLP`/`NAACL`/`EACL`, `ICML`, `NeurIPS`, `ICLR`, `COLM`,
//! `CVPR`, `AAAI`, `IJCAI`) without losing scientific prose, equations, author
//! macros, bibliography stems, figures, or tables.
//!
//! Design invariants (grounded in `venue_catalog.json` and `docs/DOCUMENT_PIPELINE.md`):
//! - Zero tuning hyperparameters: every limit, geometry dimension, required
//!   section, exempt heading, forbidden package, and anonymity rule traces
//!   directly to `venue_catalog.json`.
//! - Zero silent destruction: stripped prior-venue blocks (`NeurIPS Paper
//!   Checklist`, `Acknowledgments`, `Contribution Statement`) are returned in
//!   `archived_sections` for durable backup, and appendices for strict
//!   separate-supplementary venues (`AAAI`, `IJCAI`, `CVPR`) are split into a
//!   standalone compilable `supplementary.tex`.
//! - Zero package option clashes: venue-owned preamble boilerplate is separated
//!   from author-defined scientific macros, and target-forbidden packages
//!   (e.g. AAAI's 21 forbidden packages) are stripped with harmless compile
//!   shims when needed.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::ResearchResult;
use crate::research::figures::{self, PalettePreset};
use crate::research::venue::{self, BODY_END_LABEL};

pub const VENUE_MIGRATION_SCHEMA: &str = "tofu.paper.venue-migration/v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VenueGeometry {
    pub two_column: bool,
    pub paper_size: String,
    pub font_size_pt: f64,
    pub textwidth_cm: f64,
    pub columnwidth_cm: f64,
    pub textheight_cm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VenueProfile {
    pub edition_id: Option<String>,
    pub venue_label: String,
    pub venue_slug: String,
    pub family: String,
    pub year: Option<i64>,
    pub status: String,
    pub stage: String,
    pub paper_type: String,
    pub track: Option<String>,
    pub track_option: Option<String>,
    pub page_limit: u64,
    pub max_total_pages: Option<u64>,
    pub geometry: VenueGeometry,
    pub main_style_file: Option<String>,
    pub owned_files: Vec<String>,
    pub bib_style: String,
    pub citation_style: String,
    pub double_blind: bool,
    pub forbid_acknowledgements: bool,
    pub allows_inline_appendix: bool,
    pub required_sections: Vec<String>,
    pub exempt_sections: Vec<String>,
    pub forbidden_sections: Vec<String>,
    pub forbidden_packages: Vec<String>,
    pub submission_ready_if_official_kit: bool,
    pub draft_label: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractedManuscript {
    pub detected_source_venue: String,
    pub detected_source_family: String,
    pub detected_source_style: Option<String>,
    pub source_two_column: bool,
    pub title: String,
    pub running_title: Option<String>,
    pub authors: String,
    pub abstract_body: String,
    pub preserved_user_preamble: String,
    pub stripped_preamble_lines: Vec<String>,
    pub stripped_forbidden_packages: Vec<String>,
    pub body_before_bib: String,
    pub bib_files: Vec<String>,
    pub inline_thebibliography: Option<String>,
    pub appendix_block: Option<String>,
    pub uses_cvpr_abbrevs: bool,
    pub uses_natbib_macros: bool,
    pub uses_hyperref_macros: bool,
    pub uses_math_commands_tex: bool,
}

#[derive(Debug, Clone)]
pub struct MigrationOptions {
    pub stage: String,
    pub paper_type: Option<String>,
    pub track: Option<String>,
    pub draft_on: Option<String>,
    pub palette: Option<PalettePreset>,
    pub authors_override: Option<String>,
    pub adapt_floats: bool,
    pub split_appendix_for_strict_venues: bool,
    pub official_kit: Option<Value>,
}

impl Default for MigrationOptions {
    fn default() -> Self {
        Self {
            stage: "submission".to_string(),
            paper_type: None,
            track: None,
            draft_on: None,
            palette: None,
            authors_override: None,
            adapt_floats: true,
            split_appendix_for_strict_venues: true,
            official_kit: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloatAdaptation {
    pub file: String,
    pub kind: String,
    pub count: usize,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionReconciliation {
    pub action: String,
    pub heading: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VenueMigrationOutput {
    pub schema: String,
    pub source_venue: String,
    pub source_family: String,
    pub source_two_column: bool,
    pub target_profile: VenueProfile,
    pub official_kit_used: bool,
    pub new_main_tex: String,
    pub supplementary_tex: Option<String>,
    pub adapted_child_files: Vec<(String, String)>,
    pub archived_sections: Vec<(String, String)>,
    pub preserved_authors: String,
    pub preserved_user_preamble_lines: usize,
    pub stripped_forbidden_packages: Vec<String>,
    pub added_macro_shims: Vec<String>,
    pub section_reconciliations: Vec<SectionReconciliation>,
    pub float_adaptations: Vec<FloatAdaptation>,
    pub geometry_delta: Value,
    pub page_limit_delta: Value,
    pub manual_followups: Vec<String>,
}

// ── Geometry & Profile Resolution ────────────────────────────────────────

fn pt_str_to_cm(val: Option<&Value>, fallback_cm: f64) -> f64 {
    let Some(s) = val.and_then(Value::as_str) else {
        return fallback_cm;
    };
    let num = s.trim().trim_end_matches("pt").trim().parse::<f64>().ok();
    match num {
        Some(pt) if pt.is_finite() && pt > 0.0 => ((pt * 2.54 / 72.27) * 100.0).round() / 100.0,
        _ => fallback_cm,
    }
}

fn geometry_for_edition(family: &str, edition: Option<&Value>) -> VenueGeometry {
    let default_two_col = !matches!(family, "neurips" | "iclr" | "colm" | "eccv");
    let default_paper = if family == "acl" { "a4" } else { "letter" };
    let default_font = if family == "acl" { 11.0 } else { 10.0 };
    let (def_tw, def_cw, def_th) = match family {
        "acl" => (16.0, 7.7, 24.76),
        "icml" => (17.14, 8.25, 22.86),
        "neurips" | "iclr" | "colm" => (13.97, 13.97, 22.86),
        "cvpr" => (17.46, 8.33, 22.54),
        "aaai" => (17.78, 8.41, 22.86),
        "ijcai" => (17.78, 8.57, 22.86),
        _ => {
            if default_two_col {
                (17.14, 8.25, 22.86)
            } else {
                (13.97, 13.97, 22.86)
            }
        }
    };

    let Some(begin) = edition
        .and_then(|e| e.pointer("/layout/begin"))
        .and_then(Value::as_object)
    else {
        return VenueGeometry {
            two_column: default_two_col,
            paper_size: default_paper.to_string(),
            font_size_pt: default_font,
            textwidth_cm: def_tw,
            columnwidth_cm: def_cw,
            textheight_cm: def_th,
        };
    };

    let two_col = begin
        .get("twocolumn")
        .and_then(Value::as_str)
        .map(|s| s.trim() == "1")
        .unwrap_or(default_two_col);
    let pw_cm = pt_str_to_cm(begin.get("paperwidth"), 21.59);
    let paper_size = if (pw_cm - 21.0).abs() < 0.3 {
        "a4".to_string()
    } else {
        "letter".to_string()
    };
    let font_size_pt = begin
        .get("fontsize")
        .and_then(Value::as_str)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(default_font);
    VenueGeometry {
        two_column: two_col,
        paper_size,
        font_size_pt,
        textwidth_cm: pt_str_to_cm(begin.get("textwidth"), def_tw),
        columnwidth_cm: pt_str_to_cm(begin.get("columnwidth"), def_cw),
        textheight_cm: pt_str_to_cm(begin.get("textheight"), def_th),
    }
}

fn default_bib_style_for_family(family: &str, edition: Option<&Value>) -> String {
    if let Some(files) = edition
        .and_then(|e| e.get("files"))
        .and_then(Value::as_object)
    {
        for k in files.keys() {
            if let Some(stem) = k.strip_suffix(".bst") {
                return stem.to_string();
            }
        }
    }
    match family {
        "acl" => "acl_natbib".to_string(),
        "icml" => "icml2027".to_string(),
        "iclr" => "iclr2027_conference".to_string(),
        "colm" => "colm2026_conference".to_string(),
        "neurips" => "plainnat".to_string(),
        "cvpr" => "ieeenat_fullname".to_string(),
        "aaai" => "aaai2027".to_string(),
        "ijcai" => "named".to_string(),
        _ => "plainnat".to_string(),
    }
}

fn citation_style_for_family(family: &str) -> &'static str {
    match family {
        "cvpr" | "eccv" => "numeric_natbib",
        "ijcai" => "named_ijcai",
        _ => "author_year_natbib",
    }
}

/// Resolve a complete `VenueProfile` from `venue_catalog.json` for a target venue.
/// Handles pinned editions, rolling editions (`arr`), explicit `draft_on` fallbacks
/// (e.g. `NeurIPS 2027` on `neurips-2026`), and human venue labels (e.g. `"ICML 2027"`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_target_profile(
    target_venue: &str,
    target_year: Option<&Value>,
    stage: &str,
    paper_type: Option<&str>,
    track: Option<&str>,
    draft_on: Option<&str>,
    catalogue: &Value,
) -> ResearchResult<(VenueProfile, Option<Value>)> {
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else if stage.eq_ignore_ascii_case("final") {
        "camera_ready"
    } else {
        stage.trim()
    };

    // First attempt strict flexible resolution against pinned catalogue.
    let strict_res = venue::resolve_edition_flexible(
        target_venue,
        target_year,
        track,
        paper_type,
        eff_stage,
        draft_on,
        catalogue,
    );

    if let Ok(resolved) = strict_res {
        let ed = resolved["edition"].clone();
        let target_ed = &resolved["target"];
        let family = ed
            .get("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| venue::venue_family_for_label(target_venue))
            .to_string();
        let slug = ed
            .get("venue")
            .and_then(Value::as_str)
            .unwrap_or(family.as_str())
            .to_string();
        let label = target_ed
            .get("conference")
            .and_then(Value::as_str)
            .or_else(|| ed.get("conference").and_then(Value::as_str))
            .unwrap_or(target_venue)
            .to_string();
        let submission_ready = resolved["submission_ready"].as_bool().unwrap_or(false);
        let draft_label = resolved["draft_label"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let eff_paper_type = resolved["paper_type"]
            .as_str()
            .unwrap_or(if family == "acl" { "long" } else { "regular" })
            .to_string();
        let eff_track = resolved["track"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let track_opt = eff_track.as_deref().and_then(|tr| {
            ed.get("tracks")
                .and_then(|t| t.get(tr))
                .and_then(|t| t.get("option"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let page_limit = resolved["page_limit"].as_u64().unwrap_or_else(|| {
            venue::venue_page_limit(Some(&ed), &label, Some(&eff_paper_type), eff_stage)
        });
        let max_total_pages = venue::venue_max_total_pages(Some(&ed), eff_stage);
        let required_sections = venue::venue_required_sections(Some(&ed), &label, eff_stage)
            .into_iter()
            .map(|(h, _, _)| h)
            .collect();
        let exempt_sections = venue::venue_exempt_headings(&label, Some(&ed));
        let forbidden_sections = if family == "ijcai" && eff_stage == "submission" {
            vec![
                "Contribution Statement".to_string(),
                "Acknowledgments".to_string(),
            ]
        } else if ed
            .pointer("/anonymity/forbid_acknowledgements")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && eff_stage == "submission"
        {
            vec!["Acknowledgments".to_string()]
        } else {
            Vec::new()
        };
        let forbidden_packages = venue::venue_forbidden_packages(Some(&ed), &label);
        let owned_files = ed
            .get("owned_files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let profile = VenueProfile {
            edition_id: ed.get("id").and_then(Value::as_str).map(str::to_string),
            venue_label: label,
            venue_slug: slug,
            family: family.clone(),
            year: target_ed
                .get("year")
                .and_then(Value::as_i64)
                .or_else(|| ed.get("year").and_then(Value::as_i64)),
            status: ed
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pinned")
                .to_string(),
            stage: eff_stage.to_string(),
            paper_type: eff_paper_type,
            track: eff_track,
            track_option: track_opt,
            page_limit,
            max_total_pages,
            geometry: geometry_for_edition(&family, Some(&ed)),
            main_style_file: ed
                .get("main_style_file")
                .and_then(Value::as_str)
                .map(str::to_string),
            owned_files,
            bib_style: default_bib_style_for_family(&family, Some(&ed)),
            citation_style: citation_style_for_family(&family).to_string(),
            double_blind: ed
                .pointer("/anonymity/double_blind")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            forbid_acknowledgements: ed
                .pointer("/anonymity/forbid_acknowledgements")
                .and_then(Value::as_bool)
                .unwrap_or(family == "acl"),
            allows_inline_appendix: !venue::venue_forbids_inline_appendix(&family),
            required_sections,
            exempt_sections,
            forbidden_sections,
            forbidden_packages,
            submission_ready_if_official_kit: submission_ready,
            draft_label,
        };
        return Ok((profile, Some(ed)));
    }

    // If strict resolution failed ONLY because no year was supplied on a per-year venue
    // (e.g. caller passed `"ICML"` or `"NeurIPS"` or `"ICLR"` or `"AAAI"`), pick the venue's
    // pinned edition cleanly when `target_year` was omitted; if an explicit year was requested
    // and refused (e.g. unverified future year without `draft_on` or superseded year), propagate
    // the strict refusal!
    let explicit_year_supplied = target_year
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
        || venue::parse_venue_year_from_label(target_venue).is_some();
    if explicit_year_supplied {
        return Err(strict_res.unwrap_err());
    }

    if let Some((ed, _)) = venue::resolve_label_edition_match(target_venue, catalogue) {
        if ed.get("status").and_then(Value::as_str) == Some("pinned") {
            let yr_val = ed.get("year").cloned();
            let slug = ed
                .get("venue")
                .and_then(Value::as_str)
                .unwrap_or(target_venue);
            return resolve_target_profile(
                slug,
                yr_val.as_ref(),
                eff_stage,
                paper_type,
                track,
                draft_on,
                catalogue,
            );
        }
    }

    Err(strict_res.unwrap_err())
}

/// Summarize every edition in `venue_catalog.json` for agent planning (`action = "list_venues"`).
pub fn list_supported_venues(catalogue: &Value) -> Value {
    let mut rows = Vec::new();
    for ed in venue::editions(None, catalogue) {
        let Some(obj) = ed.as_object() else { continue };
        let family = obj
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                venue::venue_family_for_label(
                    obj.get("venue").and_then(Value::as_str).unwrap_or(""),
                )
            });
        let geom = geometry_for_edition(family, Some(&ed));
        let req_sections: Vec<String> = obj
            .get("required_sections")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.get("heading").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let exempt_sections = venue::venue_exempt_headings(family, Some(&ed));
        let forbidden_packages = venue::venue_forbidden_packages(Some(&ed), family);
        rows.push(json!({
            "edition_id": obj.get("id").cloned().unwrap_or(Value::Null),
            "venue": obj.get("venue").cloned().unwrap_or(Value::Null),
            "family": family,
            "conference": obj.get("conference").cloned().unwrap_or(Value::Null),
            "year": obj.get("year").cloned().unwrap_or(Value::Null),
            "status": obj.get("status").cloned().unwrap_or(Value::Null),
            "draft_fallback": obj.get("draft_fallback").cloned().unwrap_or(Value::Null),
            "main_style_file": obj.get("main_style_file").cloned().unwrap_or(Value::Null),
            "page_limits": obj.get("page_limits").cloned().unwrap_or(Value::Null),
            "max_total_pages": obj.get("max_total_pages").cloned().unwrap_or(Value::Null),
            "geometry": geom,
            "citation_style": citation_style_for_family(family),
            "allows_inline_appendix": !venue::venue_forbids_inline_appendix(family),
            "required_sections": req_sections,
            "exempt_sections": exempt_sections,
            "forbidden_packages_count": forbidden_packages.len(),
            "tracks": obj.get("tracks").and_then(Value::as_object).map(|t| t.keys().cloned().collect::<Vec<_>>()),
        }));
    }
    json!({
        "schema": venue::SCHEMA,
        "total_editions": rows.len(),
        "pinned_editions": rows.iter().filter(|r| r["status"] == "pinned").count(),
        "editions": rows,
    })
}

// ── Brace-Balanced TeX Parsing Helpers ───────────────────────────────────

fn find_matching_delim(bytes: &[u8], open_idx: usize, open: u8, close: u8) -> Option<usize> {
    if open_idx >= bytes.len() || bytes[open_idx] != open {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Find the first unescaped occurrence of `\cmd` (not a prefix of a longer command)
/// outside comments, followed by optional `[...]` and `{arg}`, returning `(start, end_excl, arg)`.
fn extract_command_braced_arg(tex: &str, cmd: &str) -> Option<(usize, usize, String)> {
    let bytes = tex.as_bytes();
    let needle = format!("\\{cmd}");
    let nb = needle.as_bytes();
    let mut i = 0usize;
    while i + nb.len() < bytes.len() {
        if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(nb) {
            let after = i + nb.len();
            if after < bytes.len() && bytes[after].is_ascii_alphabetic() {
                i += 1;
                continue;
            }
            let mut j = after;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let Some(close_b) = find_matching_delim(bytes, j, b'[', b']') else {
                    i += 1;
                    continue;
                };
                j = close_b + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
            }
            if j < bytes.len() && bytes[j] == b'{' {
                if let Some(close_c) = find_matching_delim(bytes, j, b'{', b'}') {
                    return Some((i, close_c + 1, tex[j + 1..close_c].to_string()));
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_twocolumn_bracket_block(tex: &str) -> Option<(usize, usize, String)> {
    let bytes = tex.as_bytes();
    let needle = b"\\twocolumn";
    let mut i = 0usize;
    while i + needle.len() < bytes.len() {
        if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(needle) {
            let after = i + needle.len();
            if after < bytes.len() && bytes[after].is_ascii_alphabetic() {
                i += 1;
                continue;
            }
            let mut j = after;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                if let Some(close) = find_matching_delim(bytes, j, b'[', b']') {
                    return Some((i, close + 1, tex[j + 1..close].to_string()));
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_title_formatting_wrappers(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    static RE_LEAD_WRAP: OnceLock<Regex> = OnceLock::new();
    let re = RE_LEAD_WRAP.get_or_init(|| {
        Regex::new(
            r"^(?:\s*\\vspace\*?\{[^{}]*\}|\s*\\(?:Large|LARGE|large|normalsize|bfseries|bf|scshape|itshape)\b)+",
        )
        .expect("lead wrap regex")
    });
    s = re.replace(&s, "").trim().to_string();
    s
}

fn extract_icml_authors(block: &str) -> Option<String> {
    let mut names = Vec::new();
    let mut cursor = 0usize;
    while let Some((rel_s, rel_e, name)) =
        extract_command_braced_arg(&block[cursor..], "icmlauthor")
    {
        let _ = rel_s;
        let clean = name.trim();
        if !clean.is_empty() {
            names.push(clean.to_string());
        }
        cursor += rel_e;
    }
    (!names.is_empty()).then(|| names.join(" \\and "))
}

/// Detect the source manuscript's current venue from `main.tex` and optional `.tofu_paper_meta.json`.
pub fn detect_source_venue(
    main_tex: &str,
    meta: Option<&Value>,
) -> (String, String, Option<String>, bool) {
    let clean = venue::strip_tex_comments_for_conformance(main_tex);
    let pkgs = venue::extract_loaded_packages(&clean);

    let mut style_pkg: Option<String> = None;
    let mut detected_family: Option<&'static str> = None;
    for (pkg, _) in &pkgs {
        if let Some(fam) = venue::style_package_venue_family(pkg) {
            style_pkg = Some(pkg.clone());
            detected_family = Some(fam);
            break;
        }
    }

    let meta_venue = meta
        .and_then(|m| m.get("venue"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if detected_family.is_none() {
        if clean.contains("\\icmltitle{") || clean.contains("\\icmltitlerunning{") {
            detected_family = Some("icml");
        } else if clean.contains("\\iclrfinalcopy") {
            detected_family = Some("iclr");
        } else if clean.contains("\\def\\confName{CVPR}") {
            detected_family = Some("cvpr");
        } else if let Some(mv) = meta_venue {
            let fam = venue::venue_family_for_label(mv);
            if fam != "generic" {
                detected_family = Some(fam);
            }
        }
    }

    let family = detected_family.unwrap_or("generic").to_string();
    let label = if let Some(mv) = meta_venue {
        // Trust metadata venue if it agrees with the detected style family (or no style pkg loaded).
        if style_pkg.is_none() || venue::venue_family_for_label(mv) == family {
            mv.to_string()
        } else {
            style_pkg.clone().unwrap_or_else(|| family.to_uppercase())
        }
    } else if let Some(ref sp) = style_pkg {
        sp.clone()
    } else {
        "generic".to_string()
    };

    let preamble = clean
        .split_once(r"\begin{document}")
        .map_or(clean.as_str(), |(p, _)| p);
    let two_col = preamble.contains("twocolumn")
        || matches!(family.as_str(), "acl" | "icml" | "cvpr" | "aaai" | "ijcai");
    (label, family, style_pkg, two_col)
}

/// Packages that are emitted by `frame_main_tex`, `frame_fallback_ccfa_tex`,
/// `COMMON_CCFA_PKGS`, or `figure_preamble_packages`, plus venue-owned layout packages
/// that must never be carried over verbatim across a venue switch (preventing option clashes).
fn is_venue_or_managed_package(pkg: &str) -> bool {
    if venue::style_package_venue_family(pkg).is_some() {
        return true;
    }
    matches!(
        pkg.to_ascii_lowercase().as_str(),
        "times"
            | "latexsym"
            | "inconsolata"
            | "fontenc"
            | "inputenc"
            | "microtype"
            | "geometry"
            | "titlesec"
            | "fancyhdr"
            | "lineno"
            | "flushend"
            | "balance"
            | "hyperref"
            | "url"
            | "soul"
            | "natbib"
            | "caption"
            | "subcaption"
            | "amsmath"
            | "amssymb"
            | "amsthm"
            | "booktabs"
            | "multirow"
            | "colortbl"
            | "adjustbox"
            | "xcolor"
            | "tikz"
            | "pgfplots"
            | "graphicx"
            | "placeins"
            | "algorithm"
            | "algorithmic"
    )
}

fn is_template_boilerplate_preamble_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('%') {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "\\documentclass",
        "\\usetikzlibrary",
        "\\usepgfplotslibrary",
        "\\pgfplotsset",
        "\\raggedbottom",
        "\\renewcommand{\\topfraction}",
        "\\renewcommand{\\bottomfraction}",
        "\\renewcommand{\\textfraction}",
        "\\renewcommand{\\floatpagefraction}",
        "\\renewcommand{\\dbltopfraction}",
        "\\renewcommand{\\dblfloatpagefraction}",
        "\\setcounter{topnumber}",
        "\\setcounter{bottomnumber}",
        "\\setcounter{totalnumber}",
        "\\setcounter{dbltopnumber}",
        "\\clubpenalty=",
        "\\widowpenalty=",
        "\\displaywidowpenalty=",
        "\\renewcommand{\\algorithmiccomment}",
        "\\newtheorem{theorem}",
        "\\newtheorem{proposition}",
        "\\newtheorem{lemma}",
        "\\newtheorem{definition}",
        "\\definecolor{tofu",
        "\\definecolor{darkblue}",
        "\\definecolor{cvprblue}",
        "\\titlespacing",
        "\\titleformat",
        "\\pagestyle{",
        "\\fancyhf{",
        "\\fancyhead",
        "\\fancyfoot",
        "\\lhead{",
        "\\rhead{",
        "\\renewcommand{\\headrulewidth}",
        "\\setlength{\\headheight}",
        "\\iclrfinalcopy",
        "\\icmltitlerunning",
        "\\def\\confName",
        "\\def\\confYear",
        "\\def\\paperID",
        "\\pdfpagewidth",
        "\\pdfpageheight",
        "\\urlstyle{",
        "\\def\\UrlFont",
        "\\frenchspacing",
        "\\IfFileExists{flushend.sty}",
        "\\input{preamble}",
        "\\input{preamble.tex}",
        "\\input{math_commands}",
        "\\input{math_commands.tex}",
        "\\providecommand{\\citep}",
        "\\providecommand{\\citet}",
        "\\providecommand{\\citealp}",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn remove_span_from_preamble(preamble: &str, cmd: &str) -> String {
    let mut cur = preamble.to_string();
    while let Some((s, e, _)) = extract_command_braced_arg(&cur, cmd) {
        cur.replace_range(s..e, "");
    }
    cur
}

/// Parse an existing `main.tex` losslessly into its scientific components + author macros,
/// separating out all venue template boilerplate.
pub fn parse_existing_manuscript(
    main_tex: &str,
    meta: Option<&Value>,
    target_forbidden_packages: &[String],
) -> ExtractedManuscript {
    let (source_venue, source_family, source_style, source_two_column) =
        detect_source_venue(main_tex, meta);

    let (raw_preamble, raw_doc) = match main_tex.find("\\begin{document}") {
        Some(pos) => (
            &main_tex[..pos],
            &main_tex[pos + "\\begin{document}".len()..],
        ),
        None => ("", main_tex),
    };
    let doc_before_end = match raw_doc.rfind("\\end{document}") {
        Some(pos) => &raw_doc[..pos],
        None => raw_doc,
    };

    // 1. Extract Title, Running Title, Authors
    let running_title = extract_command_braced_arg(raw_preamble, "icmltitlerunning")
        .or_else(|| extract_command_braced_arg(doc_before_end, "icmltitlerunning"))
        .map(|(_, _, t)| strip_title_formatting_wrappers(&t))
        .filter(|s| !s.is_empty());

    let mut title = extract_command_braced_arg(raw_preamble, "title")
        .or_else(|| extract_command_braced_arg(doc_before_end, "title"))
        .or_else(|| extract_command_braced_arg(doc_before_end, "icmltitle"))
        .map(|(_, _, t)| strip_title_formatting_wrappers(&t))
        .unwrap_or_default();

    let mut authors = extract_command_braced_arg(raw_preamble, "author")
        .or_else(|| extract_command_braced_arg(doc_before_end, "author"))
        .map(|(_, _, a)| strip_title_formatting_wrappers(&a))
        .unwrap_or_default();

    // 2. Inspect `\twocolumn[...]` header (used by ICML and ToFu fallback)
    let mut working_doc = doc_before_end.to_string();
    let mut fallback_abstract: Option<String> = None;
    if let Some((s, e, block)) = extract_twocolumn_bracket_block(&working_doc) {
        if block.contains("\\icmltitle") || block.contains("\\maketitle") {
            if title.is_empty() {
                if let Some((_, _, t)) = extract_command_braced_arg(&block, "icmltitle") {
                    title = strip_title_formatting_wrappers(&t);
                }
            }
            if authors.is_empty() {
                if let Some(a) = extract_icml_authors(&block) {
                    authors = a;
                }
            }
            // Extract ToFu fallback abstract inside `\twocolumn[\begin{@twocolumnfalse}...\textbf{Abstract.} ...\end{minipage}...]`
            static RE_FB_ABS: OnceLock<Regex> = OnceLock::new();
            let re_fb_abs = RE_FB_ABS.get_or_init(|| {
                Regex::new(r"(?s)\\textbf\{Abstract\.?\}\s*(.*?)\\end\{minipage\}")
                    .expect("fallback abs regex")
            });
            if let Some(cap) = re_fb_abs.captures(&block) {
                fallback_abstract = Some(cap[1].trim().to_string());
            }
            working_doc.replace_range(s..e, "");
        }
    }

    // 3. Extract Abstract
    static RE_ABS_ENV: OnceLock<Regex> = OnceLock::new();
    let re_abs = RE_ABS_ENV.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{abstract\}(.*?)\\end\{abstract\}").expect("abs env regex")
    });
    let abstract_body = if let Some((range, inner)) = re_abs
        .captures(&working_doc)
        .and_then(|cap| Some((cap.get(0)?.range(), cap.get(1)?.as_str().trim().to_string())))
    {
        working_doc.replace_range(range, "");
        inner
    } else {
        fallback_abstract.unwrap_or_default()
    };

    // Strip title/author/maketitle/linenumbers/printAffiliationsAndNotice from working_doc
    working_doc = remove_span_from_preamble(&working_doc, "title");
    working_doc = remove_span_from_preamble(&working_doc, "author");
    working_doc = remove_span_from_preamble(&working_doc, "date");
    working_doc = remove_span_from_preamble(&working_doc, "affiliations");
    working_doc = remove_span_from_preamble(&working_doc, "printAffiliationsAndNotice");
    static RE_DOC_BOILER: OnceLock<Regex> = OnceLock::new();
    let re_doc_boiler = RE_DOC_BOILER.get_or_init(|| {
        Regex::new(r"(?m)^\s*(?:\\maketitle|\\linenumbers|\\FloatBarrier\s*\n\s*\\label\{tofu-pipeline-body-end\}|\\label\{tofu-pipeline-body-end\})\s*$")
            .expect("doc boiler regex")
    });
    working_doc = re_doc_boiler.replace_all(&working_doc, "").to_string();
    // Also strip inline `\label{tofu-pipeline-body-end}` if on its own or combined
    working_doc = working_doc.replace(&format!("\\label{{{BODY_END_LABEL}}}"), "");

    // 4. Separate Bibliography and Appendix cleanly (handling BOTH orderings:
    //    `body -> bibliography -> appendix` AND `body -> appendix -> bibliography`)
    static RE_BIB_CMD: OnceLock<Regex> = OnceLock::new();
    let re_bib_cmd = RE_BIB_CMD
        .get_or_init(|| Regex::new(r"\\bibliography\s*\{([^}]+)\}").expect("bib cmd regex"));
    static RE_BIB_STYLE: OnceLock<Regex> = OnceLock::new();
    let re_bib_style = RE_BIB_STYLE
        .get_or_init(|| Regex::new(r"\\bibliographystyle\s*\{[^}]+\}").expect("bib style regex"));
    static RE_THEBIB: OnceLock<Regex> = OnceLock::new();
    let re_thebib = RE_THEBIB.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{thebibliography\}.*?\\end\{thebibliography\}")
            .expect("thebib regex")
    });

    let mut bib_files: Vec<String> = Vec::new();
    for cap in re_bib_cmd.captures_iter(&working_doc) {
        for part in cap[1].split(',') {
            let clean = part.trim().trim_end_matches(".bib").to_string();
            if !clean.is_empty() && !bib_files.contains(&clean) {
                bib_files.push(clean);
            }
        }
    }
    let inline_thebibliography = re_thebib.find(&working_doc).map(|m| m.as_str().to_string());

    // Remove `\bibliographystyle{...}`, `\bibliography{...}`, `\begin{thebibliography}...`,
    // and CVPR's `{\small \bibliographystyle{...} \bibliography{...}}` wrapper cleanly.
    static RE_CVPR_BIB_WRAP: OnceLock<Regex> = OnceLock::new();
    let re_cvpr_bib = RE_CVPR_BIB_WRAP.get_or_init(|| {
        Regex::new(
            r"(?s)\{\s*\\small\s*\\bibliographystyle\{[^}]+\}\s*\\bibliography\{[^}]+\}\s*\}",
        )
        .expect("cvpr bib wrap regex")
    });
    working_doc = re_cvpr_bib.replace_all(&working_doc, "").to_string();
    working_doc = re_bib_style.replace_all(&working_doc, "").to_string();
    working_doc = re_bib_cmd.replace_all(&working_doc, "").to_string();
    working_doc = re_thebib.replace_all(&working_doc, "").to_string();

    // Split off `\appendix` block (if present), preserving any trailing NeurIPS checklist separately
    // so checklist reconciliation can inspect it cleanly.
    let (body_before_bib, appendix_block) = match working_doc.find("\\appendix") {
        Some(pos) => {
            let before = working_doc[..pos].trim().to_string();
            let app = working_doc[pos..].trim().to_string();
            (before, Some(app))
        }
        None => (working_doc.trim().to_string(), None),
    };

    // 5. Filter preamble: keep ALL author-defined macros & non-venue packages, drop venue boilerplate
    //    and target-forbidden packages!
    let mut cleaned_pre = remove_span_from_preamble(raw_preamble, "title");
    cleaned_pre = remove_span_from_preamble(&cleaned_pre, "author");
    cleaned_pre = remove_span_from_preamble(&cleaned_pre, "date");
    cleaned_pre = remove_span_from_preamble(&cleaned_pre, "affiliations");
    cleaned_pre = remove_span_from_preamble(&cleaned_pre, "icmltitlerunning");

    let forbidden_set: HashSet<String> = target_forbidden_packages
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    static RE_PKG_LINE: OnceLock<Regex> = OnceLock::new();
    let re_pkg_line = RE_PKG_LINE.get_or_init(|| {
        Regex::new(
            r"^\s*\\(?:usepackage|RequirePackage)\s*(?:\[([^\]]*)\])?\s*\{([^}]+)\}\s*(?:%.*)?$",
        )
        .expect("pkg line regex")
    });

    let uses_math_commands_tex = raw_preamble.contains("math_commands");
    let mut kept_lines: Vec<String> = Vec::new();
    let mut stripped_lines: Vec<String> = Vec::new();
    let mut stripped_forbidden: Vec<String> = Vec::new();
    let mut seen_kept_pkgs: HashSet<String> = HashSet::new();

    for line in cleaned_pre.lines() {
        let trimmed = line.trim();
        if is_template_boilerplate_preamble_line(trimmed) {
            if !trimmed.is_empty() && !trimmed.starts_with('%') {
                stripped_lines.push(trimmed.to_string());
            }
            continue;
        }
        if let Some(cap) = re_pkg_line.captures(trimmed) {
            let opts = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let pkgs: Vec<&str> = cap[2]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let mut keep_pkgs = Vec::new();
            for p in pkgs {
                let plc = p.to_ascii_lowercase();
                if forbidden_set.contains(&plc) {
                    if !stripped_forbidden.contains(&p.to_string()) {
                        stripped_forbidden.push(p.to_string());
                    }
                    stripped_lines.push(format!("\\usepackage{{{p}}} (forbidden by target venue)"));
                } else if is_venue_or_managed_package(p) {
                    stripped_lines.push(format!("\\usepackage{{{p}}}"));
                } else if seen_kept_pkgs.insert(plc) {
                    keep_pkgs.push(p);
                }
            }
            if !keep_pkgs.is_empty() {
                if opts.is_empty() {
                    kept_lines.push(format!("\\usepackage{{{}}}", keep_pkgs.join(",")));
                } else {
                    kept_lines.push(format!("\\usepackage[{opts}]{{{}}}", keep_pkgs.join(",")));
                }
            }
            continue;
        }
        kept_lines.push(line.to_string());
    }

    let preserved_user_preamble = kept_lines.join("\n").trim().to_string();
    let all_body_text = format!(
        "{}\n{}\n{}",
        abstract_body,
        body_before_bib,
        appendix_block.as_deref().unwrap_or("")
    );
    static RE_CVPR_ABBR: OnceLock<Regex> = OnceLock::new();
    let re_cvpr_abbr = RE_CVPR_ABBR
        .get_or_init(|| Regex::new(r"\\(?:ie|eg|etal|etc|wrt)\b").expect("cvpr abbr regex"));
    static RE_NATBIB_USE: OnceLock<Regex> = OnceLock::new();
    let re_natbib_use = RE_NATBIB_USE
        .get_or_init(|| Regex::new(r"\\(?:citep|citet|citealp|citealt)\b").expect("natbib regex"));
    static RE_HYPERREF_USE: OnceLock<Regex> = OnceLock::new();
    let re_hyperref_use = RE_HYPERREF_USE.get_or_init(|| {
        Regex::new(r"\\(?:href|texorpdfstring|autoref)\b").expect("hyperref regex")
    });

    ExtractedManuscript {
        detected_source_venue: source_venue,
        detected_source_family: source_family,
        detected_source_style: source_style,
        source_two_column,
        title: if title.is_empty() {
            "Untitled Paper".to_string()
        } else {
            title
        },
        running_title,
        authors: if authors.is_empty() {
            "Anonymous Authors".to_string()
        } else {
            authors
        },
        abstract_body,
        preserved_user_preamble,
        stripped_preamble_lines: stripped_lines,
        stripped_forbidden_packages: stripped_forbidden,
        body_before_bib,
        bib_files,
        inline_thebibliography,
        appendix_block,
        uses_cvpr_abbrevs: re_cvpr_abbr.is_match(&all_body_text),
        uses_natbib_macros: re_natbib_use.is_match(&all_body_text),
        uses_hyperref_macros: re_hyperref_use.is_match(&all_body_text),
        uses_math_commands_tex,
    }
}

// ── Top-Level Section Splitting & Venue Reconciliation ───────────────────

#[derive(Debug, Clone)]
struct SectionBlock {
    starred: bool,
    heading: String,
    content: String,
}

fn find_top_level_sections(body: &str) -> (String, Vec<SectionBlock>) {
    static RE_SEC: OnceLock<Regex> = OnceLock::new();
    let re_sec = RE_SEC.get_or_init(|| {
        Regex::new(r"(?m)^[ \t]*\\section(\*?)(?:\[[^\]]*\])?\{\s*([^{}]+?)\s*\}")
            .expect("top sec regex")
    });
    let matches: Vec<_> = re_sec
        .captures_iter(body)
        .filter_map(|cap| {
            let full = cap.get(0)?;
            let heading = cap.get(2)?.as_str().trim().to_string();
            let starred = cap.get(1).is_some_and(|m| m.as_str() == "*");
            Some((full.start(), full.end(), starred, heading))
        })
        .collect();
    let Some(&(first_start, _, _, _)) = matches.first() else {
        return (body.to_string(), Vec::new());
    };
    let prefix = body[..first_start].to_string();
    let mut blocks = Vec::new();
    for (idx, &(_, full_end, starred, ref heading)) in matches.iter().enumerate() {
        let next_start = matches.get(idx + 1).map_or(body.len(), |m| m.0);
        blocks.push(SectionBlock {
            starred,
            heading: heading.clone(),
            content: body[full_end..next_start].trim().to_string(),
        });
    }
    (prefix, blocks)
}

fn norm_heading(h: &str) -> String {
    h.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn is_conclusion_heading(h: &str) -> bool {
    matches!(
        norm_heading(h).as_str(),
        "conclusion"
            | "conclusions"
            | "discussion and conclusion"
            | "conclusion and future work"
            | "conclusions and future work"
    )
}

fn render_section_block(b: &SectionBlock) -> String {
    let star = if b.starred { "*" } else { "" };
    if b.content.is_empty() {
        format!("\\section{star}{{{}}}", b.heading)
    } else {
        format!("\\section{star}{{{}}}\n{}", b.heading, b.content)
    }
}

fn neurips_checklist_scaffold() -> String {
    r#"% Complete every answer below before submitting to NeurIPS (\answerYes{}, \answerNo{}, or \answerNA{}).
\begin{enumerate}
\item {\bf Claims}: Do the main claims made in the abstract and introduction accurately reflect the paper's contributions and scope?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Limitations}: Does the paper discuss the limitations of the work performed by the authors?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Theory assumptions and proofs}: For each theoretical result, does the paper provide the full set of assumptions and a complete (and correct) proof?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Experimental result reproducibility}: Does the paper fully disclose all the information needed to reproduce the main experimental results of the paper?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Open access to data and code}: Does the paper provide open access to the data and code, with sufficient instructions to faithfully reproduce the main experimental results?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Experimental setting/details}: Does the paper specify all the training and test details necessary to understand the results?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Experiment statistical significance}: Does the paper report error bars suitably and correctly defined or other appropriate information about the statistical significance of the experiments?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Experiments compute resources}: For each experiment, does the paper provide sufficient information on the computer resources needed to reproduce the experiments?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Code of ethics}: Does the research conducted in the paper conform, in every respect, with the NeurIPS Code of Ethics?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Broader impacts}: Does the paper discuss both potential positive societal impacts and negative societal impacts of the work performed?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Safeguards}: Does the paper describe safeguards that have been put in place for responsible release of data or models that have a high risk for misuse?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Licenses for existing assets}: Are the creators or original owners of assets used in the paper properly credited and are the license and terms of use explicitly mentioned and properly respected?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf New assets}: Are new assets introduced in the paper well documented and is the documentation provided alongside the assets?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Crowdsourcing and research with human subjects}: For crowdsourcing experiments and research with human subjects, does the paper include the full text of instructions given to participants and screenshots, if applicable?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Institutional review board (IRB) approvals or equivalent for research with human subjects}: Does the paper describe potential risks incurred by study participants and whether IRB approvals were obtained?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\item {\bf Declaration of LLM usage}: Does the paper describe the usage of LLMs if it is an important, original, or non-standard component of the core methods in this research?
  \item[] Answer: \answerTODO{}
  \item[] Justification: \justificationTODO{}
\end{enumerate}"#
        .to_string()
}

fn required_section_starter(heading: &str, target_family: &str) -> String {
    match norm_heading(heading).as_str() {
        "limitations" => "% Summarize concrete scope boundaries, failure modes, and assumptions of the work.\nWe leave extension beyond the evaluated settings and assumptions discussed above to future work.".to_string(),
        "impact statement" => "% Mandatory ICML Impact Statement (exempt from page limit).\nThis paper presents work whose goal is to advance the field of Machine Learning. There are many potential societal consequences of our work, none which we feel must be specifically highlighted here.".to_string(),
        "ai disclosure statement" | "ai use statement" | "llm usage statement" => format!(
            "% Mandatory {target_family} AI/LLM disclosure statement (exempt from page limit). Verify exact wording with the authors before submission.\nLarge language models were used solely for editorial polishing and formatting assistance; all scientific claims, experiments, and analyses were verified by the authors."
        ),
        "neurips paper checklist" => neurips_checklist_scaffold(),
        _ => format!("% Required section for {target_family}: complete before submission."),
    }
}

/// Reconcile sections for the target venue:
/// - Archive stale prior-venue sections (`NeurIPS Paper Checklist`, forbidden `Acknowledgments`
///   or IJCAI `Contribution Statement`)
/// - Reposition `Limitations` (exempt & unnumbered after Conclusion for ACL/ARR; counted inside
///   main body for NeurIPS/ICML/ICLR/COLM/CVPR/AAAI/IJCAI)
/// - Carry over & rename equivalent AI/LLM/Ethics statements across venues
/// - Scaffold any missing target-venue mandatory sections
/// - Split `\appendix` into `supplementary.tex` for AAAI/IJCAI/CVPR when requested
fn reconcile_sections_for_target(
    body_before_bib: &str,
    appendix_block: Option<&str>,
    child_tex_files: &[(String, String)],
    target: &VenueProfile,
    split_appendix: bool,
) -> (
    String,
    Option<String>,
    Option<String>,
    Vec<SectionReconciliation>,
    Vec<(String, String)>,
    Vec<String>,
) {
    let (prefix, blocks) = find_top_level_sections(body_before_bib);
    let mut reconciliations = Vec::new();
    let mut archived_sections: Vec<(String, String)> = Vec::new();
    let mut manual_followups: Vec<String> = Vec::new();

    // Also inspect appendix_block for trailing NeurIPS checklist (official NeurIPS places checklist after appendix!)
    let mut working_appendix = appendix_block.map(str::to_string);
    let mut extracted_neurips_checklist: Option<SectionBlock> = None;
    if let Some(ref app_txt) = working_appendix {
        let (app_pre, app_secs) = find_top_level_sections(app_txt);
        let mut kept_app_secs = Vec::new();
        for b in app_secs {
            if norm_heading(&b.heading) == "neurips paper checklist" {
                extracted_neurips_checklist = Some(b);
            } else {
                kept_app_secs.push(b);
            }
        }
        if extracted_neurips_checklist.is_some() {
            let mut rebuilt = app_pre.trim().to_string();
            for b in kept_app_secs {
                if !rebuilt.is_empty() {
                    rebuilt.push_str("\n\n");
                }
                rebuilt.push_str(&render_section_block(&b));
            }
            working_appendix = if rebuilt.trim() == "\\appendix" || rebuilt.trim().is_empty() {
                None
            } else {
                Some(rebuilt)
            };
        }
    }

    let is_blind = target.stage == "submission" || target.stage == "rebuttal";
    let target_exempt_norm: HashSet<String> = target
        .exempt_sections
        .iter()
        .map(|h| norm_heading(h))
        .collect();

    let mut body_secs: Vec<SectionBlock> = Vec::new();
    let mut exempt_tail_secs: Vec<SectionBlock> = Vec::new();
    let mut limitations_block: Option<SectionBlock> = None;
    let mut ai_statement_block: Option<SectionBlock> = None;
    let mut post_appendix_checklist: Option<SectionBlock> = None;
    if let Some(cl) = extracted_neurips_checklist {
        if target.family == "neurips" {
            post_appendix_checklist = Some(cl);
        } else {
            archived_sections.push((
                "archived_neurips_checklist.tex".to_string(),
                render_section_block(&cl),
            ));
            reconciliations.push(SectionReconciliation {
                action: "archived_stale_section".to_string(),
                heading: cl.heading,
                detail: format!(
                    "Archived prior-venue NeurIPS Paper Checklist before porting to {}",
                    target.venue_label
                ),
            });
        }
    }

    for mut b in blocks {
        let nh = norm_heading(&b.heading);

        // 1. Archive NeurIPS Paper Checklist when leaving NeurIPS
        if nh == "neurips paper checklist" {
            if target.family == "neurips" {
                post_appendix_checklist = Some(b);
            } else {
                archived_sections.push((
                    "archived_neurips_checklist.tex".to_string(),
                    render_section_block(&b),
                ));
                reconciliations.push(SectionReconciliation {
                    action: "archived_stale_section".to_string(),
                    heading: b.heading,
                    detail: format!(
                        "Archived prior-venue NeurIPS Paper Checklist before porting to {}",
                        target.venue_label
                    ),
                });
            }
            continue;
        }

        // 2. Archive Acknowledgments in double-blind submissions where forbidden
        if matches!(nh.as_str(), "acknowledgments" | "acknowledgements")
            && is_blind
            && target.forbid_acknowledgements
        {
            archived_sections.push((
                "archived_acknowledgments.tex".to_string(),
                render_section_block(&b),
            ));
            reconciliations.push(SectionReconciliation {
                action: "archived_forbidden_section".to_string(),
                heading: b.heading,
                detail: format!(
                    "Archived Acknowledgments (forbidden in {} double-blind {})",
                    target.venue_label, target.stage
                ),
            });
            continue;
        }

        // 3. Archive IJCAI-forbidden Contribution Statement in anonymous submissions
        if nh == "contribution statement" && target.family == "ijcai" && is_blind {
            archived_sections.push((
                "archived_contribution_statement.tex".to_string(),
                render_section_block(&b),
            ));
            reconciliations.push(SectionReconciliation {
                action: "archived_forbidden_section".to_string(),
                heading: b.heading,
                detail:
                    "Archived Contribution Statement (forbidden in anonymous IJCAI submissions)"
                        .to_string(),
            });
            continue;
        }

        // 4. Handle Limitations specially (ACL exempt after Conclusion vs counted body elsewhere)
        if nh == "limitations" {
            limitations_block = Some(b);
            continue;
        }

        // 5. Carry over AI/LLM disclosure statements across venues (ICML <-> ICLR <-> CVPR)
        if matches!(
            nh.as_str(),
            "ai disclosure statement" | "ai use statement" | "llm usage statement"
        ) {
            ai_statement_block = Some(b);
            continue;
        }

        // 6. Normalize Ethics heading for IJCAI ("Ethical Statement")
        if target.family == "ijcai"
            && matches!(
                nh.as_str(),
                "ethics statement" | "ethical considerations" | "ethics"
            )
        {
            let old = b.heading.clone();
            b.heading = "Ethical Statement".to_string();
            b.starred = true;
            reconciliations.push(SectionReconciliation {
                action: "normalized_exempt_heading".to_string(),
                heading: b.heading.clone(),
                detail: format!("Normalized '{old}' -> 'Ethical Statement' for IJCAI"),
            });
            exempt_tail_secs.push(b);
            continue;
        }

        // 7. Route remaining target-exempt sections to post-body exempt tail
        if target_exempt_norm.contains(&nh) {
            b.starred = true;
            exempt_tail_secs.push(b);
            continue;
        }

        body_secs.push(b);
    }

    // Place Limitations cleanly according to target venue rules
    if let Some(mut lim) = limitations_block {
        if target.family == "acl" {
            if !lim.starred {
                lim.starred = true;
                reconciliations.push(SectionReconciliation {
                    action: "converted_limitations_unnumbered".to_string(),
                    heading: "Limitations".to_string(),
                    detail: "Converted \\section{Limitations} to unnumbered \\section*{Limitations} after Conclusion (ACL/ARR exempt)".to_string(),
                });
            } else {
                reconciliations.push(SectionReconciliation {
                    action: "repositioned_limitations_after_conclusion".to_string(),
                    heading: "Limitations".to_string(),
                    detail: "Placed unnumbered \\section*{Limitations} after Conclusion & body-end marker (ACL/ARR exempt)".to_string(),
                });
            }
            exempt_tail_secs.insert(0, lim);
        } else {
            // Non-ACL venues count Limitations inside the main body page limit!
            if lim.starred {
                lim.starred = false;
            }
            reconciliations.push(SectionReconciliation {
                action: "moved_limitations_into_counted_body".to_string(),
                heading: "Limitations".to_string(),
                detail: format!(
                    "Placed Limitations inside counted main body before Conclusion/body-end ({} does not exempt Limitations from the {}-page limit)",
                    target.venue_label, target.page_limit
                ),
            });
            if let Some(concl_idx) = body_secs
                .iter()
                .rposition(|s| is_conclusion_heading(&s.heading))
            {
                body_secs.insert(concl_idx, lim);
            } else {
                body_secs.push(lim);
            }
        }
    }

    // Map carried-over AI/LLM statement to target venue's exact required heading (or archive if unneeded)
    let target_ai_heading = target
        .required_sections
        .iter()
        .find(|h| {
            matches!(
                norm_heading(h).as_str(),
                "ai disclosure statement" | "ai use statement" | "llm usage statement"
            )
        })
        .cloned();
    if let Some(mut ai_blk) = ai_statement_block {
        if let Some(ref target_h) = target_ai_heading {
            if norm_heading(&ai_blk.heading) != norm_heading(target_h) {
                let old_h = ai_blk.heading.clone();
                ai_blk.heading = target_h.clone();
                reconciliations.push(SectionReconciliation {
                    action: "mapped_ai_disclosure_heading".to_string(),
                    heading: target_h.clone(),
                    detail: format!(
                        "Preserved author disclosure prose and renamed '{old_h}' -> '{target_h}' for {}",
                        target.venue_label
                    ),
                });
            }
            ai_blk.starred = true;
            exempt_tail_secs.push(ai_blk);
        } else {
            archived_sections.push((
                "archived_ai_statement.tex".to_string(),
                render_section_block(&ai_blk),
            ));
            reconciliations.push(SectionReconciliation {
                action: "archived_stale_section".to_string(),
                heading: ai_blk.heading,
                detail: format!(
                    "Archived prior-venue AI/LLM statement (not required by {})",
                    target.venue_label
                ),
            });
        }
    }

    // Check every required section of target venue and scaffold if absent
    // (scanning both `main.tex` sections and any `\input`-referenced child `.tex` files
    // so headings defined inside child section files are never duplicated).
    static RE_CHILD_HEADING: OnceLock<Regex> = OnceLock::new();
    let re_child_h = RE_CHILD_HEADING.get_or_init(|| {
        Regex::new(
            r"(?im)\\(?:section|subsection|subsubsection)\*?(?:\[[^\]]*\])?\{\s*([^{}]+?)\s*\}",
        )
        .expect("child heading regex")
    });
    let mut present_headings: HashSet<String> = body_secs
        .iter()
        .chain(exempt_tail_secs.iter())
        .chain(post_appendix_checklist.iter())
        .map(|b| norm_heading(&b.heading))
        .collect();
    for (_, child_raw) in child_tex_files {
        let clean = venue::strip_tex_comments_for_conformance(child_raw);
        for cap in re_child_h.captures_iter(&clean) {
            present_headings.insert(norm_heading(&cap[1]));
        }
    }

    for req_h in &target.required_sections {
        let nh = norm_heading(req_h);
        if present_headings.contains(&nh) {
            continue;
        }
        let starter = SectionBlock {
            starred: true,
            heading: req_h.clone(),
            content: required_section_starter(req_h, &target.venue_label),
        };
        if nh == "neurips paper checklist" {
            post_appendix_checklist = Some(starter);
            manual_followups.push(
                "Complete all 16 NeurIPS Paper Checklist items (replace every \\answerTODO{} and \\justificationTODO{}) before submitting".to_string(),
            );
        } else if target_exempt_norm.contains(&nh) {
            exempt_tail_secs.push(starter);
            manual_followups.push(format!(
                "Review and finalize scaffolded required section '\\section*{{{req_h}}}' for {}",
                target.venue_label
            ));
        } else {
            body_secs.push(starter);
            manual_followups.push(format!(
                "Review and finalize scaffolded required section '{req_h}' for {}",
                target.venue_label
            ));
        }
        reconciliations.push(SectionReconciliation {
            action: "scaffolded_required_section".to_string(),
            heading: req_h.clone(),
            detail: format!(
                "Scaffolded mandatory {} section '{req_h}'",
                target.venue_label
            ),
        });
    }

    // Reassemble body (prefix + body_secs + exempt_tail_secs)
    let mut out_parts: Vec<String> = Vec::new();
    if !prefix.trim().is_empty() {
        out_parts.push(prefix.trim().to_string());
    }
    for b in body_secs {
        out_parts.push(render_section_block(&b));
    }
    for b in exempt_tail_secs {
        out_parts.push(render_section_block(&b));
    }
    let reconciled_body = out_parts.join("\n\n");

    // Handle appendix for separate-supplementary venues (AAAI / IJCAI / CVPR)
    let mut final_inline_appendix = working_appendix;
    let mut split_supplementary_body: Option<String> = None;
    if !target.allows_inline_appendix && split_appendix {
        if let Some(app_raw) = final_inline_appendix.take() {
            split_supplementary_body = Some(app_raw);
            reconciliations.push(SectionReconciliation {
                action: "split_appendix_to_supplementary".to_string(),
                heading: "Appendix".to_string(),
                detail: format!(
                    "Extracted \\appendix out of main.tex into standalone `supplementary.tex` ({} forbids inline appendices past the {}-page content limit)",
                    target.venue_label, target.page_limit
                ),
            });
            manual_followups.push(format!(
                "Verify cross-references from main.tex to the split `supplementary.tex` (separate supplementary PDF required by {})",
                target.venue_label
            ));
        }
    }

    // Attach NeurIPS Paper Checklist after appendix (or after bibliography if no appendix)
    let post_bib_appendix_and_checklist = match (final_inline_appendix, post_appendix_checklist) {
        (Some(app), Some(cl)) => Some(format!("{app}\n\n{}", render_section_block(&cl))),
        (Some(app), None) => Some(app),
        (None, Some(cl)) => Some(render_section_block(&cl)),
        (None, None) => None,
    };

    (
        reconciled_body,
        post_bib_appendix_and_checklist,
        split_supplementary_body,
        reconciliations,
        archived_sections,
        manual_followups,
    )
}

// ── Column / Float Geometry Adaptation ───────────────────────────────────

fn count_tabular_columns(block: &str) -> usize {
    static RE_TAB_SPEC: OnceLock<Regex> = OnceLock::new();
    let re = RE_TAB_SPEC.get_or_init(|| {
        Regex::new(r"\\begin\{tabular\*?\}?\s*(?:\{[^}]*\})?\s*(?:\[[^\]]*\])?\s*\{([^}]+)\}|\\begin\{tabularx\}\s*\{[^}]*\}\s*\{([^}]+)\}")
            .expect("tabular spec regex")
    });
    let Some(cap) = re.captures(block) else {
        return 0;
    };
    let spec = cap
        .get(1)
        .or_else(|| cap.get(2))
        .map(|m| m.as_str())
        .unwrap_or("");
    let mut cols = 0usize;
    let bytes = spec.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'@' | b'>' | b'<' | b'!' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'{' {
                    if let Some(end) = find_matching_delim(bytes, i, b'{', b'}') {
                        i = end + 1;
                        continue;
                    }
                }
            }
            b'*' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'{' {
                    if let Some(end_n) = find_matching_delim(bytes, i, b'{', b'}') {
                        let mult = std::str::from_utf8(&bytes[i + 1..end_n])
                            .ok()
                            .and_then(|s| s.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        i = end_n + 1;
                        if i < bytes.len() && bytes[i] == b'{' {
                            if let Some(end_body) = find_matching_delim(bytes, i, b'{', b'}') {
                                let inner_spec =
                                    std::str::from_utf8(&bytes[i + 1..end_body]).unwrap_or("");
                                let inner_cols = inner_spec
                                    .bytes()
                                    .filter(|b| {
                                        matches!(
                                            b,
                                            b'l' | b'c' | b'r' | b'p' | b'm' | b'b' | b'X' | b'S'
                                        )
                                    })
                                    .count()
                                    .max(1);
                                cols += mult * inner_cols;
                                i = end_body + 1;
                                continue;
                            }
                        }
                    }
                }
            }
            b'l' | b'c' | b'r' | b'X' | b'S' => {
                cols += 1;
                i += 1;
            }
            b'p' | b'm' | b'b' => {
                cols += 1;
                i += 1;
                if i < bytes.len() && bytes[i] == b'{' {
                    if let Some(end) = find_matching_delim(bytes, i, b'{', b'}') {
                        i = end + 1;
                        continue;
                    }
                }
            }
            _ => i += 1,
        }
    }
    cols
}

fn figure_block_looks_wide(block: &str) -> bool {
    if block.contains("\\begin{subfigure}")
        || block.contains("\\begin{minipage}")
        || block.contains("max width=\\textwidth")
        || block.contains("width=\\textwidth")
        || block.contains("width=1.0\\textwidth")
        || block.contains("width=1\\textwidth")
    {
        return true;
    }
    static RE_WIDTH_FRAC: OnceLock<Regex> = OnceLock::new();
    let re = RE_WIDTH_FRAC.get_or_init(|| {
        Regex::new(r"width\s*=\s*(0\.\d+)\s*\\(?:textwidth|linewidth)").expect("width frac regex")
    });
    for cap in re.captures_iter(block) {
        if let Ok(frac) = cap[1].parse::<f64>() {
            if frac >= 0.72 {
                return true;
            }
        }
    }
    false
}

/// Adapt float environments (`figure`/`figure*`, `table`/`table*`), column width commands,
/// and column switches when switching between single-column and two-column layouts.
pub fn adapt_tex_floats_for_columns(
    file_label: &str,
    tex: &str,
    source_two_col: bool,
    target_two_col: bool,
) -> (String, Vec<FloatAdaptation>) {
    if source_two_col == target_two_col {
        return (tex.to_string(), Vec::new());
    }

    let mut counts: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
    let mut bump = |kind: &'static str, detail: &'static str| {
        *counts.entry((kind, detail)).or_insert(0) += 1;
    };

    let mut out = tex.to_string();

    if !source_two_col && target_two_col {
        // 1-col -> 2-col: promote wide floats to starred environments, sanitize specifiers,
        // and replace `\textwidth` inside narrow single-column floats with `\linewidth`.
        static RE_FIG: OnceLock<Regex> = OnceLock::new();
        let re_fig = RE_FIG.get_or_init(|| {
            Regex::new(r"(?s)\\begin\{figure\}(\[[^\]]*\])?(.*?)\\end\{figure\}")
                .expect("fig env regex")
        });
        out = re_fig
            .replace_all(&out, |cap: &regex::Captures<'_>| {
                let inner = &cap[2];
                if figure_block_looks_wide(inner) {
                    bump(
                        "promote_figure_star",
                        "Promoted wide single-column figure to two-column \\begin{figure*}[t]",
                    );
                    format!("\\begin{{figure*}}[t]{inner}\\end{{figure*}}")
                } else {
                    let fixed_inner = inner.replace("\\textwidth", "\\linewidth");
                    if fixed_inner != inner {
                        bump(
                            "fix_textwidth_in_narrow_float",
                            "Replaced \\textwidth with \\linewidth inside narrow single-column figure",
                        );
                    }
                    let spec = cap.get(1).map(|m| m.as_str()).unwrap_or("[t]");
                    let clean_spec = if spec == "[H]" { "[t]" } else { spec };
                    format!("\\begin{{figure}}{clean_spec}{fixed_inner}\\end{{figure}}")
                }
            })
            .into_owned();

        static RE_TAB: OnceLock<Regex> = OnceLock::new();
        let re_tab = RE_TAB.get_or_init(|| {
            Regex::new(r"(?s)\\begin\{table\}(\[[^\]]*\])?(.*?)\\end\{table\}")
                .expect("tab env regex")
        });
        out = re_tab
            .replace_all(&out, |cap: &regex::Captures<'_>| {
                let inner = &cap[2];
                let cols = count_tabular_columns(inner);
                if cols >= 5 || figure_block_looks_wide(inner) {
                    bump(
                        "promote_table_star",
                        "Promoted wide (>=5 col) table to two-column \\begin{table*}[t]",
                    );
                    format!("\\begin{{table*}}[t]{inner}\\end{{table*}}")
                } else {
                    let fixed_inner = inner.replace("\\textwidth", "\\linewidth");
                    if fixed_inner != inner {
                        bump(
                            "fix_textwidth_in_narrow_float",
                            "Replaced \\textwidth with \\linewidth inside narrow single-column table",
                        );
                    }
                    let spec = cap.get(1).map(|m| m.as_str()).unwrap_or("[t]");
                    let clean_spec = if spec == "[H]" { "[t]" } else { spec };
                    format!("\\begin{{table}}{clean_spec}{fixed_inner}\\end{{table}}")
                }
            })
            .into_owned();

        // Fix invalid two-column starred float specifiers (`[h]`, `[ht]`, `[b]`, `[H]` -> `[t]`)
        static RE_BAD_SPEC: OnceLock<Regex> = OnceLock::new();
        let re_bad = RE_BAD_SPEC.get_or_init(|| {
            Regex::new(r"\\begin\{(figure\*|table\*)\}\[([^\]]*)\]").expect("bad star spec regex")
        });
        out = re_bad
            .replace_all(&out, |cap: &regex::Captures<'_>| {
                let env = &cap[1];
                let spec = &cap[2];
                if (spec.contains('h') || spec.contains('H') || spec.contains('b'))
                    && !spec.contains('t')
                {
                    bump(
                        "fix_star_specifier",
                        "Sanitized starred float placement specifier to [t] for two-column LaTeX",
                    );
                    format!("\\begin{{{env}}}[t]")
                } else {
                    cap[0].to_string()
                }
            })
            .into_owned();
    } else {
        // 2-col -> 1-col: demote starred floats to standard `figure`/`table`, rescale
        // full-columnwidth graphics so narrow 2-col plots don't blow up to full single-column width,
        // and remove bare `\onecolumn`/`\twocolumn` switches.
        static RE_FIG_STAR: OnceLock<Regex> = OnceLock::new();
        let re_fig_star = RE_FIG_STAR.get_or_init(|| {
            Regex::new(r"(?s)\\begin\{figure\*\}(\[[^\]]*\])?(.*?)\\end\{figure\*\}")
                .expect("fig star regex")
        });
        out = re_fig_star
            .replace_all(&out, |cap: &regex::Captures<'_>| {
                bump(
                    "demote_figure_star",
                    "Demoted two-column \\begin{figure*} to single-column \\begin{figure}[t]",
                );
                format!("\\begin{{figure}}[t]{}\\end{{figure}}", &cap[2])
            })
            .into_owned();

        static RE_TAB_STAR: OnceLock<Regex> = OnceLock::new();
        let re_tab_star = RE_TAB_STAR.get_or_init(|| {
            Regex::new(r"(?s)\\begin\{table\*\}(\[[^\]]*\])?(.*?)\\end\{table\*\}")
                .expect("tab star regex")
        });
        out = re_tab_star
            .replace_all(&out, |cap: &regex::Captures<'_>| {
                bump(
                    "demote_table_star",
                    "Demoted two-column \\begin{table*} to single-column \\begin{table}[t]",
                );
                format!("\\begin{{table}}[t]{}\\end{{table}}", &cap[2])
            })
            .into_owned();

        static RE_COLWIDTH_FULL: OnceLock<Regex> = OnceLock::new();
        let re_cw = RE_COLWIDTH_FULL.get_or_init(|| {
            Regex::new(r"width\s*=\s*(?:(?:0\.9\d*|1(?:\.0+)?)\s*)?\\columnwidth\b")
                .expect("colwidth full regex")
        });
        let after_cw = re_cw
            .replace_all(&out, |_cap: &regex::Captures<'_>| {
                bump(
                    "rescale_columnwidth_for_onecol",
                    "Scaled full \\columnwidth graphic down to 0.78\\textwidth for single-column layout",
                );
                "width=0.78\\textwidth".to_string()
            })
            .into_owned();
        out = after_cw;

        static RE_COL_SWITCH: OnceLock<Regex> = OnceLock::new();
        let re_sw = RE_COL_SWITCH.get_or_init(|| {
            Regex::new(r"(?m)^[ \t]*\\(?:onecolumn|twocolumn)\s*$").expect("col switch regex")
        });
        out = re_sw
            .replace_all(&out, |_cap: &regex::Captures<'_>| {
                bump(
                    "strip_column_switch",
                    "Removed redundant two-column mode toggle (\\onecolumn/\\twocolumn) in single-column venue",
                );
                String::new()
            })
            .into_owned();
    }

    let adaptations = counts
        .into_iter()
        .map(|((kind, detail), count)| FloatAdaptation {
            file: file_label.to_string(),
            kind: kind.to_string(),
            count,
            detail: detail.to_string(),
        })
        .collect();
    (out, adaptations)
}

// ── End-to-End Pure Migration Entry Point ────────────────────────────────

/// Build a standalone compilable `supplementary.tex` when splitting an inline `\appendix`
/// out of a paper migrating to AAAI, IJCAI, or CVPR.
fn build_standalone_supplementary_tex(
    target: &VenueProfile,
    title: &str,
    authors: &str,
    user_preamble: &str,
    extra_palette: &str,
    appendix_body: &str,
    bib_files: &[String],
) -> String {
    let clean_app = appendix_body
        .trim()
        .strip_prefix("\\appendix")
        .unwrap_or(appendix_body.trim())
        .trim();
    let bib_line = if bib_files.is_empty() {
        String::new()
    } else {
        format!(
            "\n\\bibliographystyle{{{}}}\n\\bibliography{{{}}}\n",
            target.bib_style,
            bib_files.join(",")
        )
    };
    let hyperref_line = if target.forbidden_packages.iter().any(|p| p == "hyperref") {
        ""
    } else {
        "\\usepackage[hidelinks]{hyperref}\n"
    };
    format!(
        "\\documentclass[10pt,letterpaper]{{article}}\n\
         \\usepackage[utf8]{{inputenc}}\n\
         \\usepackage[T1]{{fontenc}}\n\
         \\usepackage{{times}}\n\
         \\usepackage[margin=1.0in]{{geometry}}\n\
         \\usepackage{{amsmath,amssymb,amsthm,booktabs,multirow,graphicx,subcaption,algorithm,algorithmic}}\n\
         \\usepackage[numbers,sort&compress]{{natbib}}\n\
         {extra_palette}\n\
         {user_preamble}\n\
         {hyperref_line}\
         \\title{{Supplementary Material: {title}}}\n\
         \\author{{{authors}}}\n\
         \\date{{}}\n\
         \\begin{{document}}\n\
         \\maketitle\n\
         \\appendix\n\
         {clean_app}\n\
         {bib_line}\
         \\end{{document}}\n"
    )
}

/// Migrate a manuscript (`main_tex` + optional included child `.tex` files) cleanly to a
/// target conference template defined in `venue_catalog.json`.
#[allow(clippy::too_many_arguments)]
pub fn migrate_manuscript(
    main_tex: &str,
    child_tex_files: &[(String, String)],
    source_meta: Option<&Value>,
    target_venue: &str,
    target_year: Option<&Value>,
    opts: &MigrationOptions,
    catalogue: &Value,
) -> ResearchResult<VenueMigrationOutput> {
    let (target_profile, target_edition) = resolve_target_profile(
        target_venue,
        target_year,
        &opts.stage,
        opts.paper_type.as_deref(),
        opts.track.as_deref(),
        opts.draft_on.as_deref(),
        catalogue,
    )?;

    let extracted =
        parse_existing_manuscript(main_tex, source_meta, &target_profile.forbidden_packages);

    let source_edition =
        venue::resolve_catalog_edition_for_label(&extracted.detected_source_venue, catalogue);
    let source_geom =
        geometry_for_edition(&extracted.detected_source_family, source_edition.as_ref());
    let source_page_limit = source_meta
        .and_then(|m| m.get("page_limit"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            venue::venue_page_limit(
                source_edition.as_ref(),
                &extracted.detected_source_venue,
                source_meta
                    .and_then(|m| m.get("paper_type"))
                    .and_then(Value::as_str),
                source_meta
                    .and_then(|m| m.get("stage"))
                    .and_then(Value::as_str)
                    .unwrap_or("submission"),
            )
        });

    // 1. Reconcile sections for target venue
    let (
        mut reconciled_body,
        mut post_bib_block,
        split_supp_body,
        section_reconciliations,
        archived_sections,
        mut manual_followups,
    ) = reconcile_sections_for_target(
        &extracted.body_before_bib,
        extracted.appendix_block.as_deref(),
        child_tex_files,
        &target_profile,
        opts.split_appendix_for_strict_venues,
    );

    // 2. Column/float geometry adaptation on main.tex body, post-bib block, and child files
    let mut float_adaptations: Vec<FloatAdaptation> = Vec::new();
    let mut adapted_child_files: Vec<(String, String)> = Vec::new();
    if opts.adapt_floats && extracted.source_two_column != target_profile.geometry.two_column {
        let (adapted_body, body_fa) = adapt_tex_floats_for_columns(
            "main.tex",
            &reconciled_body,
            extracted.source_two_column,
            target_profile.geometry.two_column,
        );
        reconciled_body = adapted_body;
        float_adaptations.extend(body_fa);

        if let Some(pb) = post_bib_block.take() {
            let (adapted_pb, pb_fa) = adapt_tex_floats_for_columns(
                "main.tex (appendix)",
                &pb,
                extracted.source_two_column,
                target_profile.geometry.two_column,
            );
            post_bib_block = Some(adapted_pb);
            float_adaptations.extend(pb_fa);
        }

        for (rel_path, raw) in child_tex_files {
            // Skip pure TikZ figure files (their internal geometry is inspected via paper_figure)
            if raw.contains("\\begin{tikzpicture}")
                && !raw.contains("\\begin{figure")
                && !raw.contains("\\begin{table")
            {
                continue;
            }
            let (adapted, fa) = adapt_tex_floats_for_columns(
                rel_path,
                raw,
                extracted.source_two_column,
                target_profile.geometry.two_column,
            );
            if adapted != *raw {
                adapted_child_files.push((rel_path.clone(), adapted));
                float_adaptations.extend(fa);
            }
        }
    }

    // 3. Build cross-venue compatibility macro shims
    let mut added_macro_shims: Vec<String> = Vec::new();
    let mut shim_lines: Vec<String> = Vec::new();
    if extracted.uses_cvpr_abbrevs
        && target_profile.family != "cvpr"
        && !extracted.preserved_user_preamble.contains("\\eg")
    {
        shim_lines.push("\\providecommand{\\eg}{e.g.\\@}".to_string());
        shim_lines.push("\\providecommand{\\ie}{i.e.\\@}".to_string());
        shim_lines.push("\\providecommand{\\etal}{et al.\\@}".to_string());
        shim_lines.push("\\providecommand{\\etc}{etc.\\@}".to_string());
        shim_lines.push("\\providecommand{\\wrt}{w.r.t.\\@}".to_string());
        added_macro_shims
            .push("CVPR Latin abbreviations (\\eg, \\ie, \\etal, \\etc, \\wrt)".to_string());
    }
    if target_profile
        .forbidden_packages
        .iter()
        .any(|p| p == "hyperref")
        && extracted.uses_hyperref_macros
    {
        shim_lines.push("\\providecommand{\\href}[2]{#2}".to_string());
        shim_lines.push("\\providecommand{\\texorpdfstring}[2]{#1}".to_string());
        shim_lines.push("\\providecommand{\\autoref}[1]{Section~\\ref{#1}}".to_string());
        added_macro_shims
            .push("hyperref-free shims (\\href, \\texorpdfstring, \\autoref) for AAAI".to_string());
    }
    if target_profile.family == "ijcai" && extracted.uses_natbib_macros {
        added_macro_shims.push(
            "natbib citation shims (\\citep -> \\cite, \\citet -> \\newcite) for IJCAI".to_string(),
        );
    }
    if extracted.uses_math_commands_tex && target_profile.family != "iclr" {
        shim_lines
            .push("\\IfFileExists{math_commands.tex}{\\input{math_commands.tex}}{}".to_string());
        added_macro_shims
            .push("preserved \\input{math_commands.tex} via \\IfFileExists".to_string());
    }

    let palette = opts.palette.unwrap_or_else(|| {
        if target_profile.family == "acl" {
            PalettePreset::Acl
        } else {
            PalettePreset::Editorial
        }
    });
    let palette_preamble = figures::figure_preamble_packages(palette);
    let mut combined_extra = palette_preamble.clone();
    if !shim_lines.is_empty() {
        combined_extra.push_str("% Cross-venue compatibility shims\n");
        combined_extra.push_str(&shim_lines.join("\n"));
        combined_extra.push('\n');
    }
    if !extracted.preserved_user_preamble.is_empty() {
        combined_extra.push_str("% Preserved author macros & domain packages\n");
        combined_extra.push_str(&extracted.preserved_user_preamble);
        combined_extra.push('\n');
    }

    // 4. Determine authors respecting double-blind submission anonymity
    let is_blind = target_profile.double_blind
        && (target_profile.stage == "submission" || target_profile.stage == "rebuttal");
    let effective_authors = if let Some(ref ov) = opts.authors_override {
        ov.trim().to_string()
    } else if is_blind {
        match target_profile.family.as_str() {
            "acl" => "Anonymous ACL submission".to_string(),
            "cvpr" => "Anonymous CVPR submission".to_string(),
            "aaai" => "Anonymous submission".to_string(),
            _ => "Anonymous Authors".to_string(),
        }
    } else {
        extracted.authors.clone()
    };

    let bibfile = if extracted.bib_files.is_empty() {
        "refs".to_string()
    } else {
        extracted.bib_files.join(",")
    };
    let clean_title = extracted.title.replace(['{', '}'], "");

    // 5. Frame new `main.tex` using official verified kit when available, else authentic fallback
    let (mut new_main_tex, official_kit_used) = if let Some(ref kit) = opts.official_kit {
        let mut kit_obj = kit.clone();
        if let Some(m) = kit_obj.as_object_mut() {
            m.insert("stage".into(), json!(target_profile.stage));
            if let Some(ref tr_opt) = target_profile.track_option {
                m.insert("track_option".into(), json!(tr_opt));
            }
            if let Some(ref rt) = extracted.running_title {
                m.insert("running_title".into(), json!(rt));
            }
            if let Some(ed) = target_edition.as_ref() {
                if let Some(ex) = ed.get("exempt_sections") {
                    m.insert("exempt_sections".into(), ex.clone());
                }
            }
        }
        let framed = venue::frame_main_tex(
            &target_profile.family,
            &kit_obj,
            &clean_title,
            &effective_authors,
            &extracted.abstract_body,
            &reconciled_body,
            &bibfile,
            &combined_extra,
        )?;
        (framed, true)
    } else {
        let bib_block = if let Some(ref thebib) = extracted.inline_thebibliography {
            thebib.clone()
        } else {
            let fallback_bst = match target_profile.family.as_str() {
                "cvpr" => "unsrtnat",
                _ => "plainnat",
            };
            format!("\\bibliographystyle{{{fallback_bst}}}\n\\bibliography{{{bibfile}}}")
        };
        let framed = venue::frame_fallback_ccfa_tex(
            &target_profile.venue_label,
            &clean_title,
            &effective_authors,
            &extracted.abstract_body,
            &reconciled_body,
            &bib_block,
            &combined_extra,
            target_profile.geometry.two_column,
        );
        (framed, false)
    };

    // If source used inline `\begin{thebibliography}` and we framed with official kit, swap `\bibliography{...}` cleanly
    if official_kit_used {
        if let Some(ref thebib) = extracted.inline_thebibliography {
            static RE_BIB_LINE: OnceLock<Regex> = OnceLock::new();
            let re = RE_BIB_LINE.get_or_init(|| {
                Regex::new(r"(?m)^(?:\\bibliographystyle\{[^}]+\}\n)?\\bibliography\{[^}]+\}")
                    .expect("bib replace regex")
            });
            new_main_tex = re.replace(&new_main_tex, thebib.as_str()).into_owned();
        }
    }

    // Re-attach post-bibliography `\appendix` / `NeurIPS Paper Checklist` strictly BEFORE `\end{document}`
    if let Some(ref pb) = post_bib_block {
        if let Some(end_pos) = new_main_tex.rfind("\\end{document}") {
            let before = new_main_tex[..end_pos].trim_end();
            new_main_tex = format!("{before}\n\n{pb}\n\n\\end{{document}}\n");
        }
    }

    // Build standalone `supplementary.tex` if appendix was split out
    let supplementary_tex = split_supp_body.map(|app_body| {
        build_standalone_supplementary_tex(
            &target_profile,
            &clean_title,
            &effective_authors,
            &extracted.preserved_user_preamble,
            &palette_preamble,
            &app_body,
            &extracted.bib_files,
        )
    });

    // 6. Compute geometry & page-limit deltas + actionable follow-ups
    let page_delta = (target_profile.page_limit as i64) - (source_page_limit as i64);
    if page_delta < 0 {
        manual_followups.push(format!(
            "Page budget tightened by {} page(s) ({} -> {} body pages): compile with `paper_compile` and trim prose/move secondary ablations to appendix without using spacing hacks",
            -page_delta, source_page_limit, target_profile.page_limit
        ));
    } else if page_delta > 0 {
        manual_followups.push(format!(
            "Page budget expanded by +{page_delta} page(s) ({source_page_limit} -> {} body pages): pull key ablations, derivations, or error analyses from appendix to fill page {} cleanly",
            target_profile.page_limit, target_profile.page_limit
        ));
    }
    if extracted.source_two_column != target_profile.geometry.two_column {
        let dir = if target_profile.geometry.two_column {
            "single-column -> two-column"
        } else {
            "two-column -> single-column"
        };
        manual_followups.push(format!(
            "Column geometry changed ({dir}: column width {:.2}cm -> {:.2}cm): run `paper_compile` to inspect rendered page contact sheet and re-verify wide/narrow figures & long display equations",
            source_geom.columnwidth_cm, target_profile.geometry.columnwidth_cm
        ));
    }
    if !official_kit_used {
        manual_followups.push(format!(
            "Offline fallback frame used (official `{}` not installed): attach/fetch the official pinned venue archive before final submission so `submission_ready` can pass",
            target_profile
                .main_style_file
                .as_deref()
                .unwrap_or("venue.sty")
        ));
    }
    if target_profile.citation_style != citation_style_for_family(&extracted.detected_source_family)
    {
        manual_followups.push(format!(
            "Citation style changed ({} -> {}): check narrative citations (e.g. '\\citet{{...}} showed' vs numeric '\\cite{{...}}') in prose",
            citation_style_for_family(&extracted.detected_source_family),
            target_profile.citation_style
        ));
    }

    let geometry_delta = json!({
        "column_layout_changed": extracted.source_two_column != target_profile.geometry.two_column,
        "source_two_column": extracted.source_two_column,
        "target_two_column": target_profile.geometry.two_column,
        "source_textwidth_cm": source_geom.textwidth_cm,
        "target_textwidth_cm": target_profile.geometry.textwidth_cm,
        "source_columnwidth_cm": source_geom.columnwidth_cm,
        "target_columnwidth_cm": target_profile.geometry.columnwidth_cm,
        "source_font_size_pt": source_geom.font_size_pt,
        "target_font_size_pt": target_profile.geometry.font_size_pt,
        "source_paper_size": source_geom.paper_size,
        "target_paper_size": target_profile.geometry.paper_size,
    });
    let page_limit_delta = json!({
        "source_page_limit": source_page_limit,
        "target_page_limit": target_profile.page_limit,
        "delta_pages": page_delta,
        "target_max_total_pages": target_profile.max_total_pages,
    });

    Ok(VenueMigrationOutput {
        schema: VENUE_MIGRATION_SCHEMA.to_string(),
        source_venue: extracted.detected_source_venue,
        source_family: extracted.detected_source_family,
        source_two_column: extracted.source_two_column,
        target_profile,
        official_kit_used,
        new_main_tex,
        supplementary_tex,
        adapted_child_files,
        archived_sections,
        preserved_authors: extracted.authors,
        preserved_user_preamble_lines: extracted
            .preserved_user_preamble
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count(),
        stripped_forbidden_packages: extracted.stripped_forbidden_packages,
        added_macro_shims,
        section_reconciliations,
        float_adaptations,
        geometry_delta,
        page_limit_delta,
        manual_followups,
    })
}

/// Helper: check whether a filename in a paper project is an owned venue style/bib file
/// from a DIFFERENT conference than `target_profile` (so it can be safely archived during switch).
pub fn is_stale_venue_style_filename(
    filename: &str,
    target_family: &str,
    target_edition: Option<&Value>,
    catalogue: &Value,
) -> bool {
    let lower = filename.to_ascii_lowercase();
    if !(lower.ends_with(".sty") || lower.ends_with(".bst") || lower.ends_with(".cls")) {
        return false;
    }
    // Never prune a file explicitly owned/required by the target edition!
    if let Some(files) = target_edition
        .and_then(|e| e.get("files"))
        .and_then(Value::as_object)
    {
        if files.keys().any(|k| k.eq_ignore_ascii_case(filename)) {
            return false;
        }
    }
    // Check against every known cataloged edition's `owned_files`
    for ed in venue::editions(None, catalogue) {
        let ed_fam = ed.get("family").and_then(Value::as_str).unwrap_or("");
        if let Some(owned) = ed.get("owned_files").and_then(Value::as_array) {
            if owned
                .iter()
                .filter_map(Value::as_str)
                .any(|f| f.eq_ignore_ascii_case(filename))
            {
                // Owned by another edition (or older year of same family not in target's files)
                if ed_fam != target_family || target_edition.is_some() {
                    return true;
                }
            }
        }
    }
    // Also catch older year venue style files not in catalog (e.g. `neurips_2025.sty`, `icml2025.sty`, `iclr2026_conference.sty`)
    if let Some(stem) = filename
        .strip_suffix(".sty")
        .or_else(|| filename.strip_suffix(".bst"))
    {
        if let Some(fam) = venue::style_package_venue_family(stem) {
            if fam != target_family {
                return true;
            }
            if let Some(main_sty) = target_edition
                .and_then(|e| e.get("main_style_file"))
                .and_then(Value::as_str)
            {
                if lower.ends_with(".sty") && !filename.eq_ignore_ascii_case(main_sty) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ICLR_MANUSCRIPT: &str = r#"\documentclass{article}
\usepackage{iclr2027_conference,times}
\input{math_commands.tex}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{booktabs}
\usepackage{bm}
\DeclareMathOperator{\SpecFold}{SpecFold}
\newcommand{\myMethod}{\textsc{SpecFold}}
\title{Spectral Folding for Long-Context KV Compression}
\author{Alice Researcher \and Bob Scientist}
\begin{document}
\maketitle
\begin{abstract}
We present \myMethod{}, reducing KV cache memory by 4x on LongBench.
\end{abstract}
\section{Introduction}
We evaluate \myMethod{} on LongBench \citep{li2024} with 3 random seeds on A100 GPUs.
\begin{figure}[t]
\centering
\includegraphics[width=0.95\textwidth]{figures/fig_overview.pdf}
\caption{Overview of \myMethod{}.}
\label{fig:overview}
\end{figure}
\section{Method}
We define $\SpecFold(\bm{K}, \bm{V})$ via rank-$r$ projection.
\section{Experiments}
\begin{table}[t]
\centering
\begin{tabular}{lccccc}
\toprule
Method & M1 & M2 & M3 & M4 & Avg \\
\midrule
Ours & 80.1 & 81.2 & 82.3 & 83.4 & 81.8 \\
\bottomrule
\end{tabular}
\caption{Main benchmark results.}
\label{tab:main}
\end{table}
\section{Limitations}
Our analysis assumes approximate low-rank key energy.
\section{Conclusion}
\myMethod{} preserves retrieval accuracy under tight memory budgets.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{AI use statement}
An LLM assisted only with grammar checks; all proofs and experiments are human-verified.
\bibliographystyle{iclr2027_conference}
\bibliography{custom_refs}
\appendix
\section{Additional Proofs}
Full derivation of Theorem 1.
\end{document}
"#;

    #[test]
    fn iclr_to_acl_preserves_macros_reorders_limitations_adapts_floats_and_passes_conformance() {
        let cat = venue::shipped_catalogue();
        let acl_kit = json!({
            "stage": "submission",
            "files": {"acl.sty": "hash", "acl_natbib.bst": "hash"},
            "main_style_file": "acl.sty"
        });
        let opts = MigrationOptions {
            official_kit: Some(acl_kit),
            ..MigrationOptions::default()
        };
        let out = migrate_manuscript(
            SAMPLE_ICLR_MANUSCRIPT,
            &[],
            None,
            "ACL 2027",
            None,
            &opts,
            &cat,
        )
        .expect("ICLR -> ACL migration succeeds");

        assert_eq!(out.source_family, "iclr");
        assert!(!out.source_two_column);
        assert_eq!(out.target_profile.family, "acl");
        assert!(out.target_profile.geometry.two_column);
        assert!(out.official_kit_used);

        let tex = &out.new_main_tex;
        // Official ACL preamble & anonymous review mode
        assert!(tex.contains("\\documentclass[11pt]{article}"), "{tex}");
        assert!(tex.contains("\\usepackage[review]{acl}"), "{tex}");
        assert!(!tex.contains("iclr2027_conference"), "{tex}");
        // Preserved author macros & custom bib filename
        assert!(
            tex.contains("\\DeclareMathOperator{\\SpecFold}{SpecFold}"),
            "{tex}"
        );
        assert!(
            tex.contains("\\newcommand{\\myMethod}{\\textsc{SpecFold}}"),
            "{tex}"
        );
        assert!(tex.contains("\\usepackage{bm}"), "{tex}");
        assert!(tex.contains("\\bibliography{custom_refs}"), "{tex}");
        // Preserved math_commands.tex safely via \IfFileExists
        assert!(tex.contains("\\IfFileExists{math_commands.tex}"), "{tex}");
        // Wide 1-col figure & 6-col table promoted to two-column starred floats
        assert!(tex.contains("\\begin{figure*}[t]"), "{tex}");
        assert!(tex.contains("\\begin{table*}[t]"), "{tex}");
        // Limitations moved AFTER Conclusion & AFTER body-end marker, unnumbered!
        let concl_pos = tex.find("\\section{Conclusion}").unwrap();
        let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
        let lim_pos = tex.find("\\section*{Limitations}").unwrap();
        let bib_pos = tex.find("\\bibliography{custom_refs}").unwrap();
        let app_pos = tex.find("\\appendix").unwrap();
        assert!(concl_pos < body_end_pos, "body-end must follow Conclusion");
        assert!(
            body_end_pos < lim_pos,
            "ACL exempt Limitations must follow body-end"
        );
        assert!(lim_pos < bib_pos, "Limitations must precede bibliography");
        assert!(bib_pos < app_pos, "Appendix must remain after bibliography");
        // Prior ICLR AI use statement archived cleanly (not required by ACL)
        assert!(!tex.contains("AI use statement"), "{tex}");
        assert!(out
            .archived_sections
            .iter()
            .any(|(name, _)| name.contains("ai_statement")));

        // Migrated ACL manuscript passes hard venue conformance gate!
        let conf = venue::audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            tex,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(
            conf["passed"], true,
            "migrated ACL tex must pass conformance: {conf}"
        );
    }

    #[test]
    fn iclr_to_icml_maps_ai_disclosure_and_scaffolds_impact_statement() {
        let cat = venue::shipped_catalogue();
        let icml_kit = json!({
            "stage": "submission",
            "files": {"icml2027.sty": "hash", "icml2027.bst": "hash"},
            "main_style_file": "icml2027.sty"
        });
        let opts = MigrationOptions {
            official_kit: Some(icml_kit),
            ..MigrationOptions::default()
        };
        let out = migrate_manuscript(
            SAMPLE_ICLR_MANUSCRIPT,
            &[],
            None,
            "ICML 2027",
            None,
            &opts,
            &cat,
        )
        .expect("ICLR -> ICML migration succeeds");

        let tex = &out.new_main_tex;
        assert!(tex.contains("\\usepackage{icml2027}"), "{tex}");
        assert!(tex.contains("\\icmltitle{Spectral Folding"), "{tex}");
        assert!(tex.contains("\\section*{AI Disclosure Statement}"), "{tex}");
        assert!(
            tex.contains("grammar checks"),
            "must keep author AI prose: {tex}"
        );
        assert!(tex.contains("\\section*{Impact Statement}"), "{tex}");
        // Limitations MUST stay BEFORE body-end in ICML (not exempt!)
        let lim_pos = tex.find("\\section{Limitations}").unwrap();
        let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
        let impact_pos = tex.find("\\section*{Impact Statement}").unwrap();
        assert!(
            lim_pos < body_end_pos,
            "ICML Limitations counts toward 8p body"
        );
        assert!(body_end_pos < impact_pos, "ICML Impact Statement is exempt");

        let conf = venue::audit_venue_conformance(
            "ICML 2027",
            "submission",
            Some("regular"),
            tex,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(
            conf["passed"], true,
            "migrated ICML tex must pass conformance: {conf}"
        );
    }

    #[test]
    fn acl_to_neurips_demotes_starred_floats_moves_limitations_into_body_and_scaffolds_checklist() {
        let cat = venue::shipped_catalogue();
        let acl_src = r#"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\title{Efficient Folding}
\author{Anonymous ACL submission}
\begin{document}
\maketitle
\begin{abstract}Short abstract.\end{abstract}
\section{Introduction}
Intro with hyperparameter learning rate 1e-4 and 3 random seeds on A100 GPUs \citep{a2024}.
\begin{figure*}[t]
\centering
\includegraphics[width=\columnwidth]{figures/fig1.pdf}
\caption{Plot.}
\label{fig:1}
\end{figure*}
\section{Conclusion}
Done.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{Limitations}
Assumes bounded rank.
\bibliography{refs}
\end{document}
"#;
        let neurips_kit = json!({
            "stage": "submission",
            "track_option": "main",
            "files": {"neurips_2026.sty": "hash"},
            "main_style_file": "neurips_2026.sty"
        });
        let opts = MigrationOptions {
            official_kit: Some(neurips_kit),
            ..MigrationOptions::default()
        };
        let out = migrate_manuscript(acl_src, &[], None, "NeurIPS 2026", None, &opts, &cat)
            .expect("ACL -> NeurIPS succeeds");

        let tex = &out.new_main_tex;
        assert!(tex.contains("\\usepackage[main]{neurips_2026}"), "{tex}");
        assert!(
            !tex.contains("\\begin{figure*}"),
            "2-col -> 1-col must demote figure*: {tex}"
        );
        assert!(
            tex.contains("width=0.78\\textwidth"),
            "should rescale full columnwidth graphic: {tex}"
        );
        let lim_pos = tex.find("\\section{Limitations}").unwrap();
        let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
        assert!(
            lim_pos < body_end_pos,
            "NeurIPS Limitations must sit inside counted 9p body"
        );
        assert!(tex.contains("\\section*{NeurIPS Paper Checklist}"), "{tex}");
        assert!(out
            .manual_followups
            .iter()
            .any(|m| m.contains("NeurIPS Paper Checklist")));
    }

    #[test]
    fn iclr_to_aaai_strips_forbidden_packages_splits_appendix_and_passes_conformance() {
        let cat = venue::shipped_catalogue();
        let src_with_forbidden = SAMPLE_ICLR_MANUSCRIPT.replace(
            "\\usepackage{bm}",
            "\\usepackage{bm}\n\\usepackage{wrapfig}\n\\usepackage{balance}\n\\usepackage{ulem}",
        );
        let aaai_kit = json!({
            "stage": "submission",
            "files": {"aaai2027.sty": "hash", "aaai2027.bst": "hash"},
            "main_style_file": "aaai2027.sty"
        });
        let opts = MigrationOptions {
            official_kit: Some(aaai_kit),
            ..MigrationOptions::default()
        };
        let out = migrate_manuscript(
            &src_with_forbidden,
            &[],
            None,
            "AAAI 2027",
            None,
            &opts,
            &cat,
        )
        .expect("ICLR -> AAAI succeeds");

        let tex = &out.new_main_tex;
        assert!(tex.contains("\\usepackage[submission]{aaai2027}"), "{tex}");
        assert!(!tex.contains("{hyperref}"), "AAAI forbids hyperref: {tex}");
        assert!(!tex.contains("{wrapfig}"), "AAAI forbids wrapfig: {tex}");
        assert!(!tex.contains("{balance}"), "AAAI forbids balance: {tex}");
        assert!(!tex.contains("{ulem}"), "AAAI forbids ulem: {tex}");
        assert!(
            !tex.contains("\\appendix"),
            "AAAI forbids inline appendix: {tex}"
        );
        assert!(
            out.supplementary_tex.is_some(),
            "appendix must be split to supplementary.tex"
        );
        assert!(out
            .supplementary_tex
            .as_deref()
            .unwrap()
            .contains("Additional Proofs"));
        assert!(out
            .stripped_forbidden_packages
            .contains(&"wrapfig".to_string()));

        let conf = venue::audit_venue_conformance(
            "AAAI 2027",
            "submission",
            Some("regular"),
            tex,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(
            conf["passed"], true,
            "migrated AAAI tex must pass conformance: {conf}"
        );
    }

    #[test]
    fn neurips_to_ijcai_archives_checklist_shims_natbib_and_splits_appendix() {
        let cat = venue::shipped_catalogue();
        let neurips_src = r#"\documentclass{article}
\usepackage[main]{neurips_2026}
\usepackage{booktabs}
\title{Graph Compression}
\author{Anonymous Author(s)}
\begin{document}
\maketitle
\begin{abstract}We compress graphs.\end{abstract}
\section{Introduction}
Uses \citep{g2024} and \citet{h2025} with hyperparameters lr=1e-3, 3 seeds on A100 GPUs.
\section{Conclusion}
Done.
\section*{Contribution Statement}
Alice led theory.
\bibliography{refs}
\appendix
\section{Proofs}
Proof details.
\section*{NeurIPS Paper Checklist}
\begin{enumerate}\item Test \answerYes{}\end{enumerate}
\end{document}
"#;
        let ijcai_kit = json!({
            "stage": "submission",
            "files": {"ijcai27.sty": "hash", "named.bst": "hash"},
            "main_style_file": "ijcai27.sty"
        });
        let opts = MigrationOptions {
            official_kit: Some(ijcai_kit),
            ..MigrationOptions::default()
        };
        let out = migrate_manuscript(neurips_src, &[], None, "IJCAI 2027", None, &opts, &cat)
            .expect("NeurIPS -> IJCAI succeeds");

        let tex = &out.new_main_tex;
        assert!(tex.contains("\\usepackage{ijcai27}"), "{tex}");
        assert!(tex.contains("\\providecommand{\\citep}"), "{tex}");
        assert!(!tex.contains("NeurIPS Paper Checklist"), "{tex}");
        assert!(!tex.contains("Contribution Statement"), "{tex}");
        assert!(!tex.contains("\\appendix"), "{tex}");
        assert!(out.supplementary_tex.is_some());
        assert!(out
            .archived_sections
            .iter()
            .any(|(n, _)| n.contains("neurips_checklist")));
        assert!(out
            .archived_sections
            .iter()
            .any(|(n, _)| n.contains("contribution_statement")));

        let conf = venue::audit_venue_conformance(
            "IJCAI 2027",
            "submission",
            Some("regular"),
            tex,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(
            conf["passed"], true,
            "migrated IJCAI tex must pass conformance: {conf}"
        );
    }

    #[test]
    fn list_supported_venues_enumerates_pinned_catalog() {
        let cat = venue::shipped_catalogue();
        let list = list_supported_venues(&cat);
        assert!(
            list["pinned_editions"].as_u64().unwrap_or(0) >= 10,
            "{list}"
        );
        let eds = list["editions"].as_array().unwrap();
        for expected in [
            "icml-2027",
            "neurips-2026",
            "iclr-2027",
            "colm-2026",
            "arr-rolling",
            "acl-2027",
            "cvpr-2027",
            "aaai-2027",
            "ijcai-2027",
        ] {
            assert!(
                eds.iter().any(|e| e["edition_id"] == expected),
                "missing expected edition {expected}"
            );
        }
    }
}
