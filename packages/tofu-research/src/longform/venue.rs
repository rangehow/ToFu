//! Venue template registry, fresh-paper framing, edition content rules,
//! portfolio policy, and citation-truth reconciliation
//! (ports `lib/longform/documents/venue_registry.py`, `venues.py`,
//! `content_rules.py`, `portfolio_policy.py`, `references.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{py_repr_str, py_repr_str_list, py_repr_value, sha256_hex};
use crate::longform::latex_scan::{iter_section_headings, py_casefold, strip_latex_comments};
use crate::longform::provenance::cite_keys;
use crate::zip_util::read_zip_bytes;
use base64::Engine;
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

pub const SCHEMA: &str = "tofu.venue-templates/1";
pub const STAGES: [&str; 3] = ["submission", "rebuttal", "camera_ready"];
pub const STATUSES: [&str; 5] = [
    "pinned",
    "not_released",
    "superseded",
    "unpinned",
    "unverified",
];
pub const OWNER_CCF_A: &str = "owner-ccf-a";

fn re_sha64() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

fn re_date() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap())
}

fn re_drive_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z]:").unwrap())
}

fn re_script_style() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?is)<(script|style)\b.*?</\1>").unwrap())
}

fn re_html_tag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn re_md_emph() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[*_`]+").unwrap())
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_space_before_punct() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+([).,;:!?\]])").unwrap())
}

fn re_space_after_open() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([(\[])\s+").unwrap())
}

fn re_references() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\bibliography\s*\{[^}]*\}|\\printbibliography(?:\s*\[[^\]]*\])?|\\begin\s*\{thebibliography\}")
            .unwrap()
    })
}

fn re_appendix_cmd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\appendix\b|\\begin\{appendices\}").unwrap())
}

fn re_end_thebibliography() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\end\s*\{thebibliography\}").unwrap())
}

fn re_tail_structural() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:end\s*\{document\}|bibliographystyle\s*\{[^}]*\}|clearpage\b|newpage\b|par\b|relax\b)",
        )
        .unwrap()
    })
}

fn re_latex_cmd_only() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[A-Za-z]+\*?").unwrap())
}

fn re_non_alnum() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9]+").unwrap())
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

// ── Venue registry (`lib/longform/documents/venue_registry.py`) ─────────────

fn cited_errors(rule: Option<&Value>, where_: &str) -> Vec<String> {
    let source = rule
        .and_then(|r| r.get("source"))
        .and_then(Value::as_object);
    let mut errors = Vec::new();
    let url = source
        .and_then(|s| s.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !url.starts_with("https://") {
        errors.push(format!(
            "{where_}: source.url must be an official https URL"
        ));
    }
    let quote = source
        .and_then(|s| s.get("quote"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if quote.trim().is_empty() {
        errors.push(format!(
            "{where_}: source.quote (verbatim official text) is missing"
        ));
    }
    errors
}

pub fn validate_catalogue(catalogue: &Value) -> Vec<String> {
    if catalogue.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return vec![format!("catalogue schema must be {}", py_repr_str(SCHEMA))];
    }
    let mut errors = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let eds = catalogue
        .get("editions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let statuses_list: Vec<String> = STATUSES.iter().map(|s| s.to_string()).collect();

    for ed in eds {
        let Some(eo) = ed.as_object() else {
            continue;
        };
        let eid = eo
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let where_ = if eid.is_empty() {
            "(edition without id)".to_string()
        } else {
            eid.clone()
        };
        if eid.is_empty() || ids.contains(&eid) {
            errors.push(format!("{where_}: id missing or duplicated"));
        }
        ids.insert(eid.clone());
        let status = eo.get("status").and_then(Value::as_str).unwrap_or("");
        if !STATUSES.contains(&status) {
            errors.push(format!(
                "{where_}: status must be one of {}",
                py_repr_str_list(&statuses_list)
            ));
        }
        if !is_truthy(eo.get("venue")) || !is_truthy(eo.get("conference")) {
            errors.push(format!("{where_}: venue and conference are required"));
        }
        let checked = val_str(eo.get("checked"));
        if !re_date().is_match(&checked) {
            errors.push(format!("{where_}: checked (YYYY-MM-DD) is required"));
        }
        if matches!(status, "not_released" | "unpinned" | "unverified") {
            let tried = eo
                .get("not_released_evidence")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let all_ok = !tried.is_empty()
                && tried.iter().all(|row| {
                    row.get("url")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.starts_with("https://"))
                        && is_truthy(row.get("result"))
                });
            if !all_ok {
                errors.push(format!(
                    "{where_}: {status} needs the official URLs tried and what each returned"
                ));
            }
            if status == "not_released"
                && !tried.iter().any(|row| {
                    row.get("result")
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.starts_with("HTTP 200"))
                        && is_truthy(row.get("quote"))
                })
            {
                errors.push(format!(
                    "{where_}: not_released needs a quoted affirmative official statement; HTTP failure alone is only unverified"
                ));
            }
            if status == "unpinned" && !is_truthy(eo.get("unpinned_reason")) {
                errors.push(format!("{where_}: unpinned needs unpinned_reason"));
            }
            continue;
        }
        let archive = eo.get("archive").and_then(Value::as_object);
        let a_url = archive
            .and_then(|a| a.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !a_url.starts_with("https://") {
            errors.push(format!(
                "{where_}: archive.url must be the official https download"
            ));
        }
        let a_sha = archive
            .and_then(|a| a.get("sha256"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !re_sha64().is_match(a_sha) {
            errors.push(format!(
                "{where_}: archive.sha256 must be a sha256 hex digest"
            ));
        }
        let a_ret = archive
            .and_then(|a| a.get("retrieved"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !re_date().is_match(a_ret) {
            errors.push(format!(
                "{where_}: archive.retrieved (YYYY-MM-DD) is required"
            ));
        }
        let files = eo.get("files").and_then(Value::as_object);
        let files_ok = files.is_some_and(|f| {
            !f.is_empty()
                && f.values()
                    .all(|v| v.as_str().is_some_and(|s| re_sha64().is_match(s)))
        });
        if !files_ok {
            errors.push(format!(
                "{where_}: files must map every official style file to its sha256"
            ));
        }
        if status == "superseded" {
            continue;
        }
        let main_style = eo
            .get("main_style_file")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !files.is_some_and(|f| f.contains_key(main_style)) {
            errors.push(format!("{where_}: main_style_file must name a pinned file"));
        }
        if let Some(owned) = eo.get("owned_files").and_then(Value::as_array) {
            let subset = owned.iter().all(|o| {
                o.as_str()
                    .is_some_and(|k| files.is_some_and(|f| f.contains_key(k)))
            });
            if !subset {
                errors.push(format!("{where_}: owned_files must be pinned files"));
            }
        }
        errors.extend(cited_errors(
            eo.get("archive_source"),
            &format!("{where_}: archive_source"),
        ));
        let limits = eo.get("page_limits").and_then(Value::as_object);
        let limits_ok = limits
            .is_some_and(|l| !l.is_empty() && l.values().all(|st| is_truthy(st.get("submission"))));
        if !limits_ok {
            errors.push(format!(
                "{where_}: page_limits needs a submission limit per paper type"
            ));
        }
        errors.extend(cited_errors(
            eo.get("page_limits_rule"),
            &format!("{where_}: page_limits_rule"),
        ));
        let anonymity = eo.get("anonymity");
        if !is_truthy(anonymity.and_then(|a| a.get("rule"))) {
            errors.push(format!("{where_}: anonymity.rule is required"));
        }
        errors.extend(cited_errors(anonymity, &format!("{where_}: anonymity")));
        if let Some(req) = eo.get("required_sections").and_then(Value::as_array) {
            for row in req {
                let heading = row.get("heading").and_then(Value::as_str);
                if !is_truthy(row.get("heading")) {
                    errors.push(format!("{where_}: a required section has no heading"));
                }
                let h_repr = match heading {
                    Some(h) => py_repr_str(h),
                    None => "None".to_string(),
                };
                errors.extend(cited_errors(
                    Some(row),
                    &format!("{where_}: required section {h_repr}"),
                ));
            }
        }
        if let Some(exempt) = eo.get("exempt_sections") {
            if is_truthy(exempt.get("headings")) {
                errors.extend(cited_errors(
                    Some(exempt),
                    &format!("{where_}: exempt_sections"),
                ));
            }
        }
        if !is_truthy(eo.get("layout")) {
            errors.push(format!(
                "{where_}: layout (measured from the official sample) is required"
            ));
        }
        if let Some(tracks) = eo.get("tracks").and_then(Value::as_object) {
            for (track, row) in tracks {
                if is_truthy(row.get("source")) {
                    errors.extend(cited_errors(
                        Some(row),
                        &format!("{where_}: track {}", py_repr_str(track)),
                    ));
                }
            }
        }
    }
    for ed in eds {
        if let Some(fb) = ed.get("draft_fallback").and_then(Value::as_str) {
            if !fb.is_empty() && !ids.contains(fb) {
                let eid = ed.get("id").and_then(Value::as_str).unwrap_or("None");
                errors.push(format!(
                    "{eid}: draft_fallback {} is not an edition",
                    py_repr_str(fb)
                ));
            }
        }
    }
    errors
}

pub fn editions(venue: Option<&str>, catalogue: &Value) -> Vec<Value> {
    catalogue
        .get("editions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| match venue {
                    None => true,
                    Some(v) => r.get("venue").and_then(Value::as_str) == Some(v),
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn edition(edition_id: &str, catalogue: &Value) -> ResearchResult<Value> {
    for row in editions(None, catalogue) {
        if row.get("id").and_then(Value::as_str) == Some(edition_id) {
            return Ok(row);
        }
    }
    Err(ResearchError::template_refused(format!(
        "no venue template edition {} in the registry",
        py_repr_str(edition_id)
    )))
}

pub fn known_style_hashes(catalogue: &Value) -> Value {
    let mut index: Map<String, Value> = Map::new();
    for row in editions(None, catalogue) {
        let Some(eid) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(files) = row.get("files").and_then(Value::as_object) {
            for digest in files.values() {
                if let Some(d) = digest.as_str() {
                    let entry = index
                        .entry(d.to_string())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = entry.as_array_mut() {
                        arr.push(Value::String(eid.to_string()));
                    }
                }
            }
        }
    }
    Value::Object(index)
}

fn describe_editions(rows: &[Value]) -> String {
    rows.iter()
        .map(|row| {
            let yr = match row.get("year") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => "rolling".to_string(),
            };
            let st = row.get("status").and_then(Value::as_str).unwrap_or("");
            format!("{yr} ({st})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn not_released_message(ed: &Value) -> String {
    let tried = ed
        .get("not_released_evidence")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    format!(
                        "{} -> {}",
                        r.get("url").and_then(Value::as_str).unwrap_or(""),
                        r.get("result").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    let fallback = ed
        .get("draft_fallback")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let advice = match fallback {
        Some(fb) => format!(
            " To draft now, set brief \"template_draft_on\": \"{fb}\"; that build is labelled a previous-year draft and can never be submission-ready."
        ),
        None => String::new(),
    };
    let status = ed.get("status").and_then(Value::as_str).unwrap_or("");
    let state = if status == "unverified" {
        "unable to verify template availability"
    } else {
        "template not yet released"
    };
    let conf = ed.get("conference").and_then(Value::as_str).unwrap_or("");
    let checked = ed.get("checked").and_then(Value::as_str).unwrap_or("");
    format!(
        "{conf}: {state} (checked {checked}: {tried}). The pipeline never builds on another year's template silently.{advice} When the venue publishes the kit, pin it (docs/DOCUMENT_PIPELINE.md, \"Updating a venue template\")."
    )
}

fn terms_for(
    ed: &Value,
    paper_type: Option<&str>,
    track: Option<&str>,
    stage: &str,
) -> ResearchResult<Value> {
    let conf = ed.get("conference").and_then(Value::as_str).unwrap_or("");
    let limits = ed
        .get("page_limits")
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::template_refused("edition missing page_limits"))?;
    let types: Vec<String> = limits.keys().cloned().collect();
    let eff_paper_type = paper_type
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| types.first().cloned())
        .unwrap_or_default();
    if !limits.contains_key(&eff_paper_type) {
        return Err(ResearchError::template_refused(format!(
            "{conf} paper_type {} is not one of {}",
            py_repr_str(&eff_paper_type),
            py_repr_str_list(&types)
        )));
    }
    if !STAGES.contains(&stage) {
        let stages_s: Vec<String> = STAGES.iter().map(|s| s.to_string()).collect();
        return Err(ResearchError::template_refused(format!(
            "stage {} is not one of {}",
            py_repr_str(stage),
            py_repr_str_list(&stages_s)
        )));
    }
    let limit = limits[&eff_paper_type]
        .get(stage)
        .filter(|v| is_truthy(Some(v)));
    let Some(limit_val) = limit else {
        let url = ed
            .pointer("/page_limits_rule/source/url")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(ResearchError::template_refused(format!(
            "{conf} publishes no {stage} page limit for {eff_paper_type} papers ({url})"
        )));
    };
    let tracks = ed.get("tracks").and_then(Value::as_object);
    let has_tracks = tracks.is_some_and(|t| !t.is_empty());
    if let Some(tr) = track.filter(|s| !s.is_empty()) {
        if !has_tracks {
            return Err(ResearchError::template_refused(format!(
                "{conf} has no tracks; omit track {}",
                py_repr_str(tr)
            )));
        }
    }
    let eff_track = track
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| tracks.and_then(|t| t.keys().next().cloned()))
        .unwrap_or_default();
    if has_tracks {
        let tmap = tracks.unwrap();
        if !tmap.contains_key(&eff_track) {
            let tkeys: Vec<String> = tmap.keys().cloned().collect();
            return Err(ResearchError::template_refused(format!(
                "{conf} track {} is not one of {}",
                py_repr_str(&eff_track),
                py_repr_str_list(&tkeys)
            )));
        }
    }
    Ok(json!({
        "paper_type": eff_paper_type,
        "track": eff_track,
        "stage": stage,
        "page_limit": limit_val,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_edition(
    venue: &str,
    year: Option<&Value>,
    track: Option<&str>,
    paper_type: Option<&str>,
    stage: &str,
    draft_on: Option<&str>,
    catalogue: &Value,
) -> ResearchResult<Value> {
    let rows = editions(Some(venue), catalogue);
    if rows.is_empty() {
        let mut known: BTreeSet<String> = BTreeSet::new();
        for r in editions(None, catalogue) {
            if let Some(v) = r.get("venue").and_then(Value::as_str) {
                known.insert(v.to_string());
            }
        }
        let known_vec: Vec<String> = known.into_iter().collect();
        return Err(ResearchError::template_refused(format!(
            "venue {} has no official template in the registry; one of {}",
            py_repr_str(venue),
            py_repr_str_list(&known_vec)
        )));
    }
    let year_empty = match year {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    };
    let target = if year_empty {
        let rolling: Vec<&Value> = rows
            .iter()
            .filter(|r| r.get("year").is_none_or(Value::is_null))
            .collect();
        if rolling.is_empty() {
            return Err(ResearchError::template_refused(format!(
                "{venue} templates are per year: brief field \"venue_year\" is required (registry: {})",
                describe_editions(&rows)
            )));
        }
        rolling[0].clone()
    } else {
        let yr_val = year.unwrap();
        let yr_int: i64 = match yr_val {
            Value::Number(n) => n
                .as_i64()
                .ok_or_else(|| ResearchError::value_error("invalid venue year"))?,
            Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
                ResearchError::value_error(format!("invalid literal for int(): {s}"))
            })?,
            _ => return Err(ResearchError::value_error("invalid venue year")),
        };
        let matches: Vec<&Value> = rows
            .iter()
            .filter(|r| r.get("year").and_then(Value::as_i64) == Some(yr_int))
            .collect();
        if matches.is_empty() {
            let yr_disp = match yr_val {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                other => other.to_string(),
            };
            return Err(ResearchError::template_refused(format!(
                "no {venue} {yr_disp} template is pinned (registry: {}). If the venue has published it, pin it (docs/DOCUMENT_PIPELINE.md, \"Updating a venue template\"); a previous year's template is never used silently.",
                describe_editions(&rows)
            )));
        }
        matches[0].clone()
    };

    let mut built = target.clone();
    let mut ready = true;
    let mut label = String::new();
    let target_status = target.get("status").and_then(Value::as_str).unwrap_or("");
    let target_conf = target
        .get("conference")
        .and_then(Value::as_str)
        .unwrap_or("");

    if target_status == "unpinned" {
        let tried = target
            .get("not_released_evidence")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|r| {
                        format!(
                            "{} -> {}",
                            r.get("url").and_then(Value::as_str).unwrap_or(""),
                            r.get("result").and_then(Value::as_str).unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        let reason = target
            .get("unpinned_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let checked = target.get("checked").and_then(Value::as_str).unwrap_or("");
        return Err(ResearchError::template_refused(format!(
            "{target_conf}: the official template is not pinned ({reason}; checked {checked}: {tried}). Pin it before building (docs/DOCUMENT_PIPELINE.md, \"Updating a venue template\")."
        )));
    }
    let draft_on_clean = draft_on.filter(|s| !s.is_empty());
    if target_status == "not_released" || target_status == "unverified" {
        let Some(do_id) = draft_on_clean else {
            return Err(ResearchError::template_refused(not_released_message(
                &target,
            )));
        };
        built = edition(do_id, catalogue)?;
        let built_venue = built.get("venue").and_then(Value::as_str);
        let target_venue = target.get("venue").and_then(Value::as_str);
        let built_status = built.get("status").and_then(Value::as_str);
        let built_year = built.get("year").and_then(Value::as_i64);
        let target_year = target.get("year").and_then(Value::as_i64);
        if built_venue != target_venue
            || built_status != Some("pinned")
            || built_year.is_none()
            || target_year.is_none()
            || built_year.unwrap() >= target_year.unwrap()
        {
            return Err(ResearchError::template_refused(format!(
                "template_draft_on {} must be a pinned earlier {venue} edition",
                py_repr_str(do_id)
            )));
        }
        ready = false;
        let built_conf = built
            .get("conference")
            .and_then(Value::as_str)
            .unwrap_or("");
        label = format!(
            "DRAFT on the {built_conf} template: {target_conf} has no verified pinned template; not submission-ready"
        );
    } else if let Some(do_id) = draft_on_clean {
        return Err(ResearchError::template_refused(format!(
            "{target_conf} has a pinned template; remove template_draft_on {}",
            py_repr_str(do_id)
        )));
    } else if target_status == "superseded" {
        let reason = target
            .get("superseded_reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("its submission cycle has closed");
        return Err(ResearchError::template_refused(format!(
            "{target_conf} is superseded ({reason}); target a current edition (registry: {})",
            describe_editions(&rows)
        )));
    }
    let terms = terms_for(&built, paper_type, track, stage)?;
    let mut out = Map::new();
    out.insert("edition".into(), built);
    out.insert("target".into(), target);
    out.insert("submission_ready".into(), json!(ready));
    out.insert("draft_label".into(), Value::String(label));
    if let Some(to) = terms.as_object() {
        for (k, v) in to {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(Value::Object(out))
}

pub fn strip_root(names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let tops: HashSet<&str> = names
        .iter()
        .map(|n| n.split('/').next().unwrap_or(""))
        .collect();
    if tops.len() == 1 && names.iter().all(|n| n.contains('/')) {
        let root = format!("{}/", tops.into_iter().next().unwrap());
        return names.iter().map(|n| n[root.len()..].to_string()).collect();
    }
    names.to_vec()
}

pub fn verify_destination(ed: &Value, requested: &str, final_url: &str) -> ResearchResult<()> {
    let pin = ed.get("archive").and_then(Value::as_object);
    let pin_url = pin.and_then(|p| p.get("url")).and_then(Value::as_str);
    let expected = if Some(requested) == pin_url {
        pin.and_then(|p| p.get("final_url"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    } else {
        ed.get("source_redirects")
            .and_then(|sr| sr.get(requested))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }
    .unwrap_or(requested);
    if final_url.trim_end_matches('/') != expected.trim_end_matches('/') {
        return Err(ResearchError::template_unverifiable(format!(
            "unrecorded redirect from {requested} to {final_url}; expected {expected}; verify and pin the destination"
        )));
    }
    Ok(())
}

fn check_safe_archive_names(names: &[String]) -> ResearchResult<()> {
    for name in names {
        if name.starts_with('/')
            || name.contains('\\')
            || name.split('/').any(|part| part == "..")
            || re_drive_prefix().is_match(name)
        {
            return Err(ResearchError::template_refused(format!(
                "unsafe archive member {}; no kit extracted",
                py_repr_str(name)
            )));
        }
    }
    Ok(())
}

/// Pure-Rust pinned archive verifier. Returns `{members_b64, digest, note}`.
pub fn verify_pinned_archive(ed: &Value, data: &[u8], final_url: &str) -> ResearchResult<Value> {
    let archive_pin = ed
        .get("archive")
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::key_error("'archive'"))?;
    let pin_url = archive_pin.get("url").and_then(Value::as_str).unwrap_or("");
    let pin_sha = archive_pin
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pin_ret = archive_pin
        .get("retrieved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conf = ed.get("conference").and_then(Value::as_str).unwrap_or("");
    let eid = ed.get("id").and_then(Value::as_str).unwrap_or("");

    verify_destination(ed, pin_url, final_url)?;
    let digest = sha256_hex(data);
    let parsed = read_zip_bytes(data).map_err(|exc| {
        ResearchError::template_refused(format!("{pin_url} is not a zip archive ({exc})"))
    })?;
    let commit: String = parsed
        .comment
        .iter()
        .map(|&b| if b < 128 { b as char } else { '\u{FFFD}' })
        .collect::<String>()
        .trim()
        .to_string();
    let mut note = String::new();
    if digest != pin_sha {
        let upstream = archive_pin
            .get("upstream_commit")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if !(upstream.is_some() && upstream == Some(commit.as_str())) {
            return Err(ResearchError::template_refused(format!(
                "{conf}: the official archive changed since it was pinned on {pin_ret} ({pin_url} is sha256 {digest}, pinned {pin_sha}). Run `scripts/document_pipeline.py venue-freshness {eid}` and re-pin before building."
            )));
        }
        note = format!(
            "archive bytes regenerated by the host; content verified by commit {commit} and every pinned file hash"
        );
    }
    let names: Vec<String> = parsed.entries.iter().map(|(n, _)| n.clone()).collect();
    check_safe_archive_names(&names)?;
    let stripped = strip_root(&names);
    let kit_dir = ed.get("kit_dir").and_then(Value::as_str).unwrap_or("");

    let mut members_bytes: HashMap<String, Vec<u8>> = HashMap::new();
    let mut member_order: Vec<String> = Vec::new();
    for ((name, bytes), rel) in parsed.entries.into_iter().zip(stripped) {
        if name.ends_with('/') || !rel.starts_with(kit_dir) {
            continue;
        }
        let leaf = rel[kit_dir.len()..].to_string();
        if members_bytes.contains_key(&leaf) {
            return Err(ResearchError::template_refused(format!(
                "duplicate official kit member {}",
                py_repr_str(&leaf)
            )));
        }
        member_order.push(leaf.clone());
        members_bytes.insert(leaf, bytes);
    }

    let empty_files = Map::new();
    let files = ed
        .get("files")
        .and_then(Value::as_object)
        .unwrap_or(&empty_files);
    let mut wrong: Vec<String> = Vec::new();
    for (leaf, pin_val) in files {
        let pin = pin_val.as_str().unwrap_or("");
        match members_bytes.get(leaf) {
            Some(bytes) if sha256_hex(bytes) == pin => {}
            _ => wrong.push(leaf.clone()),
        }
    }
    wrong.sort();
    if !wrong.is_empty() {
        return Err(ResearchError::template_refused(format!(
            "{conf}: official kit files {} are missing or differ from the pinned sha256; the venue changed its kit. Run `scripts/document_pipeline.py venue-freshness {eid}`.",
            py_repr_str_list(&wrong)
        )));
    }

    let mut members_b64 = Map::new();
    let b64 = base64::engine::general_purpose::STANDARD;
    for leaf in member_order {
        if let Some(bytes) = members_bytes.remove(&leaf) {
            members_b64.insert(leaf, Value::String(b64.encode(bytes)));
        }
    }
    Ok(json!({
        "members_b64": members_b64,
        "digest": digest,
        "note": note,
    }))
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = input[i..].find(';').filter(|&d| d <= 16) {
                let entity = &input[i + 1..i + semi];
                if let Some(decoded) = decode_html_entity(entity) {
                    out.push_str(&decoded);
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_html_entity(entity: &str) -> Option<String> {
    if let Some(rest) = entity.strip_prefix('#') {
        let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            rest.parse::<u32>().ok()?
        };
        let ch = char::from_u32(code).unwrap_or('\u{FFFD}');
        return Some(ch.to_string());
    }
    let s = match entity {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00a0}",
        "ndash" => "\u{2013}",
        "mdash" => "\u{2014}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "hellip" => "\u{2026}",
        "copy" => "\u{00a9}",
        "reg" => "\u{00ae}",
        "times" => "\u{00d7}",
        "plusmn" => "\u{00b1}",
        "minus" => "\u{2212}",
        "le" => "\u{2264}",
        "ge" => "\u{2265}",
        "ne" => "\u{2260}",
        "approx" => "\u{2248}",
        "bull" => "\u{2022}",
        "middot" => "\u{00b7}",
        _ => return None,
    };
    Some(s.to_string())
}

pub fn normalise_text(text: &str) -> String {
    let text = text
        .replace(['\u{2019}', '\u{2018}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .replace('\u{00a0}', " ");
    let text = re_md_emph().replace_all(&text, "");
    let text = re_ws().replace_all(&text, " ");
    let text = re_space_after_open().replace_all(&text, "$1");
    let text = re_space_before_punct().replace_all(&text, "$1");
    py_casefold(text.trim())
}

pub fn page_text(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = re_script_style().replace_all(&text, " ").into_owned();
    let text = re_html_tag().replace_all(&text, " ").into_owned();
    normalise_text(&unescape_html(&text))
}

pub fn rule_quotes(ed: &Value) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, Option<&Value>)> = vec![
        ("page limits".into(), ed.get("page_limits_rule")),
        ("anonymity".into(), ed.get("anonymity")),
        ("archive link".into(), ed.get("archive_source")),
        ("exempt sections".into(), ed.get("exempt_sections")),
    ];
    if let Some(reqs) = ed.get("required_sections").and_then(Value::as_array) {
        for r in reqs {
            let h = r.get("heading").cloned().unwrap_or(Value::Null);
            rows.push((format!("required section {}", py_repr_value(&h)), Some(r)));
        }
    }
    if let Some(tracks) = ed.get("tracks").and_then(Value::as_object) {
        for (name, r) in tracks {
            rows.push((format!("track {}", py_repr_str(name)), Some(r)));
        }
    }
    if let Some(extra) = ed.get("extra_rules").and_then(Value::as_array) {
        for r in extra {
            let n = r.get("name").cloned().unwrap_or(Value::Null);
            rows.push((format!("rule {}", py_repr_value(&n)), Some(r)));
        }
    }
    rows.push((
        "forbidden packages".into(),
        ed.get("forbidden_packages_rule"),
    ));

    let mut out = Vec::new();
    for (name, rule) in rows {
        let Some(src) = rule
            .and_then(|r| r.get("source"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let url = src.get("url").and_then(Value::as_str).unwrap_or("");
        let quote = src.get("quote").and_then(Value::as_str).unwrap_or("");
        if !url.is_empty() && !quote.is_empty() {
            let full_url = if let Some(member) = src
                .get("archive_member")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                format!("{url}#{member}")
            } else {
                url.to_string()
            };
            out.push((name, full_url, quote.to_string()));
        }
    }
    out
}

// ── Venues framing (`lib/longform/documents/venues.py`) ─────────────────────

pub fn venue_terms(
    venue_name: &str,
    year: Option<&Value>,
    paper_type: Option<&str>,
    track: Option<&str>,
    stage: &str,
    draft_on: Option<&str>,
    catalogue: &Value,
) -> ResearchResult<Value> {
    let resolved = resolve_edition(
        venue_name, year, track, paper_type, stage, draft_on, catalogue,
    )?;
    let ed = &resolved["edition"];
    let target = &resolved["target"];
    let tr = resolved["track"].as_str().unwrap_or("");
    let track_opt = ed
        .get("tracks")
        .and_then(|t| t.get(tr))
        .and_then(|t| t.get("option"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "paper_type": resolved["paper_type"],
        "track": resolved["track"],
        "stage": resolved["stage"],
        "page_limit": resolved["page_limit"],
        "edition": ed["id"],
        "target_edition": target["id"],
        "submission_ready": resolved["submission_ready"],
        "draft_label": resolved["draft_label"],
        "track_option": track_opt,
    }))
}

fn find_style_stem(kit: &Value, pattern: &str) -> ResearchResult<String> {
    let re = Regex::new(&format!("^(?:{pattern})$"))
        .map_err(|e| ResearchError::value_error(e.to_string()))?;
    let files = kit
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::key_error("'files'"))?;
    let mut keys: Vec<&String> = files.keys().collect();
    keys.sort();
    for leaf in keys {
        if let Some(caps) = re.captures(leaf) {
            if let Some(m) = caps.get(1) {
                return Ok(m.as_str().to_string());
            }
        }
    }
    Err(ResearchError::value_error(format!(
        "kit has no file matching {}",
        py_repr_str(pattern)
    )))
}

const COMMON_PKGS: &str = "\\usepackage{graphicx}\n\\usepackage{booktabs}\n\\usepackage{amsmath}\n\\usepackage{amssymb}\n";

fn plain_body(
    title: &str,
    authors: &str,
    abstract_: &str,
    body: &str,
    bibstyle: &str,
    bibfile: &str,
) -> String {
    let bs = if bibstyle.is_empty() {
        String::new()
    } else {
        format!("\\bibliographystyle{{{bibstyle}}}\n")
    };
    format!(
        "\\title{{{title}}}\n\\author{{{authors}}}\n\\begin{{document}}\n\\maketitle\n\\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n{body}\n\n{bs}\\bibliography{{{bibfile}}}\n\\end{{document}}\n"
    )
}

pub fn frame_main_tex(
    family: &str,
    kit: &Value,
    title: &str,
    authors: &str,
    abstract_: &str,
    body: &str,
    bibfile: &str,
) -> ResearchResult<String> {
    let is_final = kit.get("stage").and_then(Value::as_str) == Some("camera_ready");
    match family {
        "acl" => {
            let opt = if is_final { "final" } else { "review" };
            let pre = format!(
                "\\documentclass[11pt]{{article}}\n\\usepackage[{opt}]{{acl}}\n\\usepackage{{times}}\n\\usepackage{{latexsym}}\n\\usepackage[T1]{{fontenc}}\n\\usepackage[utf8]{{inputenc}}\n\\usepackage{{microtype}}\n\\usepackage{{inconsolata}}\n{COMMON_PKGS}"
            );
            Ok(format!(
                "{pre}{}",
                plain_body(title, authors, abstract_, body, "", bibfile)
            ))
        }
        "iclr" => {
            let style = find_style_stem(kit, r"(iclr\d{4}_conference)\.sty")?;
            let fin = if is_final { "\\iclrfinalcopy\n" } else { "" };
            let pre = format!(
                "\\documentclass{{article}}\n\\usepackage{{{style},times}}\n\\input{{math_commands.tex}}\n\\usepackage{{hyperref}}\n\\usepackage{{url}}\n{COMMON_PKGS}{fin}"
            );
            Ok(format!(
                "{pre}{}",
                plain_body(title, authors, abstract_, body, &style, bibfile)
            ))
        }
        "colm" => {
            let style = find_style_stem(kit, r"(colm\d{4}_conference)\.sty")?;
            let opt = if is_final { "final" } else { "submission" };
            let pre = format!(
                "\\documentclass{{article}}\n\\usepackage[{opt}]{{{style}}}\n\\usepackage{{microtype}}\n\\usepackage{{hyperref}}\n\\usepackage{{url}}\n\\usepackage{{lineno}}\n{COMMON_PKGS}"
            );
            Ok(format!(
                "{pre}{}",
                plain_body(title, authors, abstract_, body, &style, bibfile)
            ))
        }
        "neurips" => {
            let style = find_style_stem(kit, r"(neurips_\d{4})\.sty")?;
            let mut opts = kit
                .get("track_option")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("main")
                .to_string();
            if is_final {
                opts.push_str(",final");
            }
            let pre = format!(
                "\\documentclass{{article}}\n\\usepackage[{opts}]{{{style}}}\n\\usepackage[utf8]{{inputenc}}\n\\usepackage[T1]{{fontenc}}\n\\usepackage{{hyperref}}\n\\usepackage{{url}}\n\\usepackage{{microtype}}\n{COMMON_PKGS}"
            );
            Ok(format!(
                "{pre}{}",
                plain_body(title, authors, abstract_, body, "plainnat", bibfile)
            ))
        }
        "icml" => {
            let style = find_style_stem(kit, r"(icml\d{4})\.sty")?;
            let opt = if is_final { "[accepted]" } else { "" };
            Ok(format!(
                "\\documentclass{{article}}\n\\usepackage{{microtype}}\n\\usepackage{{hyperref}}\n\\usepackage{opt}{{{style}}}\n{COMMON_PKGS}\\icmltitlerunning{{{title}}}\n\\begin{{document}}\n\\twocolumn[\n  \\icmltitle{{{title}}}\n  \\begin{{icmlauthorlist}}\n    \\icmlauthor{{{authors}}}{{anon}}\n  \\end{{icmlauthorlist}}\n  \\icmlaffiliation{{anon}}{{Anonymous Institution}}\n  \\icmlcorrespondingauthor{{{authors}}}{{anonymous@example.com}}\n  \\vskip 0.3in\n]\n\\printAffiliationsAndNotice{{}}\n\\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n{body}\n\n\\bibliography{{{bibfile}}}\n\\bibliographystyle{{{style}}}\n\\end{{document}}\n"
            ))
        }
        "aaai" => {
            let style = find_style_stem(kit, r"(aaai\d{4})\.sty")?;
            let opt = if is_final { "" } else { "[submission]" };
            Ok(format!(
                "\\documentclass[letterpaper]{{article}}\n\\usepackage{opt}{{{style}}}\n\\usepackage[hyphens]{{url}}\n\\usepackage{{graphicx}}\n\\urlstyle{{rm}}\n\\def\\UrlFont{{\\rm}}\n\\usepackage{{natbib}}\n\\usepackage{{caption}}\n\\frenchspacing\n\\usepackage{{booktabs}}\n\\usepackage{{amsmath}}\n\\usepackage{{amssymb}}\n\\title{{{title}}}\n\\author{{{authors}}}\n\\affiliations{{}}\n\\begin{{document}}\n\\maketitle\n\\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n{body}\n\n\\bibliography{{{bibfile}}}\n\\end{{document}}\n"
            ))
        }
        "cvpr" => {
            let year = match kit.get("year") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let opt = if is_final { "" } else { "[review]" };
            Ok(format!(
                "\\documentclass[10pt,twocolumn,letterpaper]{{article}}\n\\usepackage{opt}{{cvpr}}\n\\input{{preamble}}\n\\definecolor{{cvprblue}}{{rgb}}{{0.21,0.49,0.74}}\n\\usepackage[pagebackref,breaklinks,colorlinks,allcolors=cvprblue]{{hyperref}}\n\\def\\confName{{CVPR}}\n\\def\\confYear{{{year}}}\n\\title{{{title}}}\n\\author{{{authors}}}\n\\begin{{document}}\n\\maketitle\n\\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n{body}\n\n{{\\small\n\\bibliographystyle{{ieeenat_fullname}}\n\\bibliography{{{bibfile}}}\n}}\n\\end{{document}}\n"
            ))
        }
        _ => Err(ResearchError::template_refused(format!(
            "no fresh-paper frame for the {family} kit; revise an existing draft written on the official kit instead (brief draft.main)"
        ))),
    }
}

// ── Content rules (`lib/longform/documents/content_rules.py`) ───────────────

fn normalised_headings(source: &str) -> Vec<String> {
    iter_section_headings(source)
        .into_iter()
        .map(|(_, _, raw_title)| {
            let no_cmd = re_latex_cmd_only().replace_all(&raw_title, "");
            let cleaned = re_non_alnum().replace_all(&no_cmd, " ");
            py_casefold(&cleaned)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn reference_only_tail(source: &str) -> (bool, String) {
    let Some(refs) = re_references().find(source) else {
        return (
            false,
            "appendix or missing reference boundary needs an independent page proof".to_string(),
        );
    };
    if re_appendix_cmd().is_match(source) {
        return (
            false,
            "appendix or missing reference boundary needs an independent page proof".to_string(),
        );
    }
    let tail = &source[refs.end()..];
    if refs.as_str().starts_with("\\begin") {
        let Some(end) = re_end_thebibliography().find(tail) else {
            return (
                false,
                "manual bibliography has no verifiable end boundary".to_string(),
            );
        };
        let body = &tail[..end.start()];
        let titles = normalised_headings(body);
        if !titles.is_empty() {
            return (
                false,
                format!(
                    "headings inside claimed reference material: {}; page placement unverified",
                    py_repr_str_list(&titles)
                ),
            );
        }
        return (
            false,
            "manual bibliography content needs an independent non-reference page proof".to_string(),
        );
    }
    let cleaned = re_tail_structural().replace_all(tail, "");
    let ok = cleaned.trim().is_empty();
    let msg = if ok {
        "conventional reference command with no additional source tail"
    } else {
        "non-reference or unknown material follows the references"
    };
    (ok, msg.to_string())
}

pub fn content_rule_rows(
    ed: &Value,
    source: &str,
    stage: &str,
    track: &str,
    pages: Option<i64>,
    page_limit: Option<i64>,
    nonreference_end_page: Option<i64>,
) -> Vec<Value> {
    let clean_src = strip_latex_comments(source);
    if stage != "submission" {
        return Vec::new();
    }
    let eid = ed.get("id").and_then(Value::as_str).unwrap_or("");
    let anonymity = ed.get("anonymity");
    let double_blind = is_truthy(anonymity.and_then(|a| a.get("double_blind")));
    let single_blind_tracks: Vec<&str> = anonymity
        .and_then(|a| a.get("single_blind_tracks"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if eid == "ijcai-2027" && double_blind && !single_blind_tracks.contains(&track) {
        let forbidden = normalised_headings(&clean_src)
            .iter()
            .any(|t| t.replace(' ', "") == "contributionstatement");
        let detail = if forbidden {
            "Contribution Statement is forbidden in anonymous IJCAI submissions"
        } else {
            "no forbidden Contribution Statement heading"
        };
        let src = anonymity
            .and_then(|a| a.get("source"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        return vec![json!({
            "check": "content.forbidden-sections",
            "ok": !forbidden,
            "detail": detail,
            "source": src,
        })];
    }
    if eid != "aaai-2027" {
        return Vec::new();
    }
    let evidence = ed
        .pointer("/exempt_sections/source")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let (ok, status, detail) = match (pages, page_limit) {
        (Some(p), Some(pl)) if p >= 1 && pl >= 1 => {
            if p <= pl {
                (
                    true,
                    "pass",
                    "all pages fit the non-reference content limit".to_string(),
                )
            } else if let Some(nre) = nonreference_end_page {
                let ok = nre >= 1 && nre <= pl;
                let st = if ok { "pass" } else { "measured_violation" };
                (
                    ok,
                    st,
                    format!(
                        "last non-reference content ends on page {nre}; content limit {pl}; extra pages must contain only references"
                    ),
                )
            } else {
                let (ok, reason) = reference_only_tail(&clean_src);
                let st = if ok { "pass" } else { "unverifiable" };
                let det = if ok {
                    "conventional reference tail; ordinary body/total limits still apply"
                        .to_string()
                } else {
                    format!("cannot prove extra pages are references-only: {reason}")
                };
                (ok, st, det)
            }
        }
        _ => (
            false,
            "unverifiable",
            "cannot verify references-only extra pages without page measurements".to_string(),
        ),
    };
    vec![json!({
        "check": "content.references-only-extra-pages",
        "ok": ok,
        "detail": detail,
        "source": evidence,
        "status": status,
    })]
}

// ── Portfolio policy (`lib/longform/documents/portfolio_policy.py`) ─────────

fn is_official_ccf_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let host = parsed.host_str().unwrap_or("");
    host == "ccf.org.cn" || host.ends_with(".ccf.org.cn")
}

pub fn assess_portfolio(
    policy: Option<&str>,
    venue: &str,
    commitment_venue: Option<&str>,
    paper_type: Option<&str>,
    evidence: &Value,
) -> Value {
    let mut report = Map::new();
    report.insert(
        "policy".into(),
        policy
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    report.insert("venue".into(), json!(venue));
    report.insert(
        "commitment_venue".into(),
        commitment_venue
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    report.insert("submission_ready".into(), json!(true));
    report.insert("failures".into(), json!([]));
    report.insert("tier".into(), Value::Null);

    let Some(pol) = policy else {
        report.insert(
            "detail".into(),
            json!("generic venue behavior unchanged; no portfolio tier restriction"),
        );
        return Value::Object(report);
    };

    let mut failures: Vec<String> = Vec::new();
    if pol != OWNER_CCF_A {
        failures.push(format!("unknown portfolio policy {}", py_repr_str(pol)));
    }
    let target = if venue == "arr" {
        commitment_venue
    } else {
        Some(venue)
    };
    if venue == "colm" || target == Some("colm") {
        failures.push("owner portfolio: never submit to COLM".to_string());
    }
    if venue == "arr" && commitment_venue.is_none_or(str::is_empty) {
        failures.push("owner portfolio: ARR requires a named CCF-A commitment venue".to_string());
    }

    let source = evidence
        .get("source")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    report.insert("official_list".into(), source.clone());

    let rec_status = match paper_type {
        None => "not_assessed",
        Some("regular" | "long") => "within_list_scope",
        Some(_) => "outside_list_scope",
    };
    report.insert(
        "recognition_scope".into(),
        json!({
            "status": rec_status,
            "source": evidence.get("recognition_scope").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
            "detail": "Conference target tier and publication-recognition eligibility are different. Paper type does not change the target conference tier.",
        }),
    );

    let verified = evidence.get("status").and_then(Value::as_str) == Some("verified")
        && is_truthy(source.get("edition"))
        && is_truthy(source.get("edition_date"))
        && is_truthy(source.get("retrieved"))
        && is_official_ccf_url(source.get("url").and_then(Value::as_str).unwrap_or(""));

    let entry = target
        .and_then(|t| evidence.get("venues").and_then(|v| v.get(t)))
        .and_then(Value::as_object);
    let tier = if verified {
        entry
            .and_then(|e| e.get("tier"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    report.insert("tier".into(), tier);

    let target_repr = match target {
        Some(t) => py_repr_str(t),
        None => "None".to_string(),
    };
    if !verified {
        failures.push(
            "owner portfolio: official CCF list edition/tier unable to verify; submission readiness refused"
                .to_string(),
        );
    } else if entry.is_none_or(|e| {
        !is_truthy(e.get("quote"))
            || !is_truthy(e.get("url"))
            || !is_official_ccf_url(e.get("url").and_then(Value::as_str).unwrap_or(""))
    }) {
        failures.push(format!(
            "owner portfolio: no official CCF tier evidence for {target_repr}"
        ));
    } else if entry.and_then(|e| e.get("tier")).and_then(Value::as_str) != Some("A") {
        let t_val = entry
            .and_then(|e| e.get("tier"))
            .cloned()
            .unwrap_or(Value::Null);
        failures.push(format!(
            "owner portfolio: {target_repr} is not verified CCF A (tier {})",
            py_repr_value(&t_val)
        ));
    }
    report.insert("submission_ready".into(), json!(failures.is_empty()));
    report.insert(
        "failures".into(),
        Value::Array(failures.into_iter().map(Value::String).collect()),
    );
    Value::Object(report)
}

// ── Citation truth reconciliation (`lib/longform/documents/references.py`) ──

pub fn reference_metadata(entry: Option<&Value>) -> Value {
    let empty = Map::new();
    let eo = entry.and_then(Value::as_object).unwrap_or(&empty);
    let mut authors: Vec<String> = eo
        .get("authors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| val_str(Some(v)))
                .filter(|s| !s.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();
    if authors.is_empty() && is_truthy(eo.get("author")) {
        authors.push(val_str(eo.get("author")));
    }
    json!({
        "title": val_str(eo.get("title")).trim().to_string(),
        "authors": authors,
        "year": val_str(eo.get("year")).trim().to_string(),
        "doi": val_str(eo.get("doi")).trim().to_string(),
    })
}

pub fn reference_status(row: &Value, metadata: &Value) -> (String, String) {
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unverified");
    let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
    if status == "skipped" {
        if reason == "backend_unavailable" {
            return ("unverifiable".to_string(), reason.to_string());
        }
        return (
            "unverified".to_string(),
            if reason.is_empty() {
                "verification_skipped".to_string()
            } else {
                reason.to_string()
            },
        );
    }
    if !matches!(status, "verified" | "mismatch" | "not_found" | "retracted") {
        return (
            "unverified".to_string(),
            if reason.is_empty() {
                format!("unknown_status:{status}")
            } else {
                reason.to_string()
            },
        );
    }
    if status == "verified" {
        let missing: Vec<&str> = ["title", "authors", "year"]
            .into_iter()
            .filter(|k| !is_truthy(metadata.get(*k)))
            .collect();
        if !missing.is_empty() {
            return (
                "unverified".to_string(),
                format!("missing_bib_metadata:{}", missing.join(",")),
            );
        }
    }
    (status.to_string(), reason.to_string())
}

pub fn reference_mismatch_detail(row: &Value) -> String {
    let ev = row.get("evidence").and_then(Value::as_object);
    let bib = row.get("bib").and_then(Value::as_object);
    let mut parts = Vec::new();
    if let Some(mt) = ev
        .and_then(|e| e.get("matched_title"))
        .filter(|v| is_truthy(Some(v)))
    {
        let bt = bib
            .and_then(|b| b.get("title"))
            .cloned()
            .unwrap_or(Value::Null);
        let sim = ev
            .and_then(|e| e.get("similarity"))
            .map(py_repr_value)
            .unwrap_or_else(|| "None".to_string());
        parts.push(format!(
            "title {} vs {} (similarity {sim})",
            py_repr_value(&bt),
            py_repr_value(mt)
        ));
    }
    if let (Some(by), Some(my)) = (
        bib.and_then(|b| b.get("year"))
            .filter(|v| is_truthy(Some(v))),
        ev.and_then(|e| e.get("matched_year"))
            .filter(|v| is_truthy(Some(v))),
    ) {
        parts.push(format!(
            "year {} vs {}",
            val_str(Some(by)),
            val_str(Some(my))
        ));
    }
    let authors = bib
        .and_then(|b| b.get("authors"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let matched = ev
        .and_then(|e| e.get("matched_authors"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    if let (Some(a), Some(m)) = (authors, matched) {
        parts.push(format!(
            "first author {} vs {}",
            py_repr_value(&a[0]),
            py_repr_value(&m[0])
        ));
    }
    if parts.is_empty() {
        "title, year or first-author check failed".to_string()
    } else {
        parts.join("; ")
    }
}

pub fn reference_describe(row: &Value) -> String {
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
    let detail = match (status, reason) {
        ("not_found", "missing_bib_entry") => "no bibliography entry has this key".to_string(),
        ("not_found", _) => "the scholarly index has no matching work".to_string(),
        ("retracted", _) => "the scholarly index marks the work as retracted".to_string(),
        ("unverifiable", _) => {
            "the scholarly index was unavailable, so the citation could not be verified".to_string()
        }
        ("unverified", r) => format!(
            "verification did not complete ({})",
            if r.is_empty() { "skipped" } else { r }
        ),
        ("mismatch", _) => reference_mismatch_detail(row),
        (_, r) => r.to_string(),
    };
    let key = row.get("key").cloned().unwrap_or(Value::Null);
    format!(
        "deliver.references: citation {} is {status}: {detail}",
        py_repr_value(&key)
    )
}

pub fn collect_cited_keys(texts: &Map<String, Value>) -> Vec<String> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for val in texts.values() {
        let text = val.as_str().unwrap_or("");
        for (k, _) in cite_keys(text) {
            keys.insert(k);
        }
    }
    keys.into_iter().collect()
}

pub fn reconcile_references(
    cited: &[String],
    entries_by_key: &Map<String, Value>,
    verified_by_key: &Map<String, Value>,
) -> Value {
    let mut rows: Vec<Value> = Vec::with_capacity(cited.len());
    for key in cited {
        match entries_by_key.get(key) {
            None => rows.push(json!({
                "key": key,
                "status": "not_found",
                "reason": "missing_bib_entry",
                "bib": reference_metadata(None),
                "evidence": {},
            })),
            Some(entry) => {
                let default_row = json!({
                    "key": key,
                    "status": "unverified",
                    "reason": "no_verification_row",
                    "evidence": {},
                });
                let row = verified_by_key.get(key).unwrap_or(&default_row);
                let metadata = reference_metadata(Some(entry));
                let (status, reason) = reference_status(row, &metadata);
                let ev = row
                    .get("evidence")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                rows.push(json!({
                    "key": key,
                    "status": status,
                    "reason": reason,
                    "bib": metadata,
                    "evidence": ev,
                }));
            }
        }
    }
    rows.sort_by(|a, b| {
        a.get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("key").and_then(Value::as_str).unwrap_or(""))
    });
    let verified_count = rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("verified"))
        .count();
    let failures: Vec<Value> = rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) != Some("verified"))
        .map(|r| Value::String(reference_describe(r)))
        .collect();
    json!({
        "rows": rows,
        "cited": cited,
        "checked": {
            "citations": cited.len(),
            "verified": verified_count,
        },
        "failures": failures,
    })
}
