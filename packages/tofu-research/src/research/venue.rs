//! Venue template registry (restored trimmed cut, 2026-12-12): edition
//! catalogue validation, per-year edition resolution with draft-on labeling,
//! and pinned-archive verification. Content-rule/conformance probing from
//! the historical longform module is not restored; the document executor
//! enforces pin + page-limit at intake and verifies the archive digest.
//! Data: `venue_catalog.json` (schema `tofu.venue-templates/1`), recovered
//! from the retired Python registry (`lib/longform/documents/venue_templates.json`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{py_repr_str, py_repr_str_list, sha256_hex};
use crate::zip_util::{read_zip_bytes_bounded, read_zip_comment, MAX_RESEARCH_ARCHIVE_BYTES};
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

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
pub const BODY_END_LABEL: &str = "tofu-pipeline-body-end";
pub const APPENDIX_START_LABEL: &str = "tofu-pipeline-appendix-start";

fn re_sha64() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").expect("valid static regex: sha64"))
}

fn re_date() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("valid static regex: date"))
}

fn re_drive_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z]:").expect("valid static regex: drive_prefix"))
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
    if let Some(tmap) = tracks.filter(|t| !t.is_empty()) {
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
    let non_empty_year = match year {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(yr_val) => Some(yr_val),
    };
    let target = if let Some(yr_val) = non_empty_year {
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
    } else {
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
        let earlier_year = matches!((built_year, target_year), (Some(by), Some(ty)) if by < ty);
        if built_venue != target_venue || built_status != Some("pinned") || !earlier_year {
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
        if let Some(top) = tops.into_iter().next() {
            let root = format!("{top}/");
            return names
                .iter()
                .map(|n| n.strip_prefix(&root).unwrap_or(n).to_string())
                .collect();
        }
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
    let comment = read_zip_comment(data).map_err(|exc| {
        ResearchError::template_refused(format!("{pin_url} is not a zip archive ({exc})"))
    })?;
    let commit: String = comment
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
                "{conf}: the official archive changed since it was pinned on {pin_ret} ({pin_url} is sha256 {digest}, pinned {pin_sha}). Re-verify venue freshness for {eid} and update the venue pin before building."
            )));
        }
        note = format!(
            "archive bytes regenerated by the host; content verified by commit {commit} and every pinned file hash"
        );
    }
    let parsed = read_zip_bytes_bounded(data, MAX_RESEARCH_ARCHIVE_BYTES).map_err(|exc| {
        ResearchError::template_refused(format!("{pin_url} is not a zip archive ({exc})"))
    })?;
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
            "{conf}: official kit files {} are missing or differ from the pinned sha256; the venue changed its kit. Re-verify venue freshness for {eid} and update the venue pin.",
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

/// The shipped edition catalogue (24 editions recovered from the retired
/// Python registry; freshness re-verification is an operator procedure,
/// see docs/DOCUMENT_PIPELINE.md "Updating a venue template").
pub fn shipped_catalogue() -> Value {
    static CATALOGUE: OnceLock<Value> = OnceLock::new();
    CATALOGUE
        .get_or_init(|| {
            serde_json::from_str(include_str!("venue_catalog.json")).expect("venue catalog parses")
        })
        .clone()
}

fn ensure_non_symlink_dir(path: &std::path::Path, rel_for_err: Option<&str>) -> ResearchResult<()> {
    let reject = || {
        ResearchError::template_refused(match rel_for_err {
            Some(rel) => format!("unsafe kit member path {}", py_repr_str(rel)),
            None => "unsafe kit destination directory".to_string(),
        })
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(reject());
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let created = if rel_for_err.is_some() {
                std::fs::create_dir(path)
            } else {
                std::fs::create_dir_all(path)
            };
            match created {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(ResearchError::template_refused(format!(
                        "cannot create kit dir: {err}"
                    )));
                }
            }
            let meta = std::fs::symlink_metadata(path).map_err(|err| {
                ResearchError::template_refused(format!("cannot inspect kit dir: {err}"))
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(reject());
            }
            Ok(())
        }
        Err(err) => Err(ResearchError::template_refused(format!(
            "cannot inspect kit dir: {err}"
        ))),
    }
}

fn write_regular_atomic_nofollow(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "kit member path must name a file",
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let check_existing = || match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlink or non-regular kit member",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };

    check_existing()?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        nanos,
        seq
    ));

    let staged = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        check_existing()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(err) = staged {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Safely decode verified official kit files (`members_b64`) into `dest_dir`.
pub fn extract_verified_kit_files(
    verified: &Value,
    dest_dir: &std::path::Path,
) -> ResearchResult<Vec<String>> {
    let Some(members) = verified.get("members_b64").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut written = Vec::new();
    let mut dest_ready = false;
    for (rel, val) in members {
        let unsafe_err = || {
            ResearchError::template_refused(format!("unsafe kit member path {}", py_repr_str(rel)))
        };
        if rel.is_empty()
            || rel.contains('\0')
            || rel.starts_with('/')
            || rel.ends_with('/')
            || rel.contains("..")
            || rel.contains('\\')
            || re_drive_prefix().is_match(rel)
            || rel
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(unsafe_err());
        }
        let mut components = Vec::new();
        for comp in std::path::Path::new(rel).components() {
            match comp {
                std::path::Component::Normal(seg) => components.push(seg),
                _ => return Err(unsafe_err()),
            }
        }
        let (file_comp, parent_comps) = components.split_last().ok_or_else(unsafe_err)?;
        let Some(encoded) = val.as_str() else {
            continue;
        };
        let bytes = b64.decode(encoded).map_err(|e| {
            ResearchError::template_refused(format!("invalid base64 for kit member {rel}: {e}"))
        })?;
        if !dest_ready {
            ensure_non_symlink_dir(dest_dir, None)?;
            dest_ready = true;
        }
        let mut current = dest_dir.to_path_buf();
        for comp in parent_comps {
            current.push(comp);
            ensure_non_symlink_dir(&current, Some(rel))?;
        }
        current.push(file_comp);
        write_regular_atomic_nofollow(&current, &bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidInput {
                unsafe_err()
            } else {
                ResearchError::template_refused(format!("cannot write kit member {rel}: {e}"))
            }
        })?;
        written.push(rel.clone());
    }
    written.sort();
    Ok(written)
}

fn re_iclr_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(iclr\d{4}_conference)\.sty").expect("valid static regex: iclr_style")
    })
}

fn re_colm_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(colm\d{4}_conference)\.sty").expect("valid static regex: colm_style")
    })
}

fn re_neurips_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(neurips_\d{4})\.sty").expect("valid static regex: neurips_style")
    })
}

fn re_icml_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(icml\d{4})\.sty").expect("valid static regex: icml_style"))
}

fn re_aaai_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(aaai\d{4})\.sty").expect("valid static regex: aaai_style"))
}

fn re_ijcai_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(ijcai\d{2,4})\.sty").expect("valid static regex: ijcai_style"))
}

fn find_style_stem(kit: &Value, re: &Regex) -> ResearchResult<String> {
    if let Some(files) = kit.get("files").and_then(Value::as_object) {
        for key in files.keys() {
            if let Some(cap) = re.captures(key) {
                return Ok(cap[1].to_string());
            }
        }
    }
    if let Some(main_style) = kit.get("main_style_file").and_then(Value::as_str) {
        if let Some(cap) = re.captures(main_style) {
            return Ok(cap[1].to_string());
        }
        if let Some(stem) = main_style.strip_suffix(".sty") {
            return Ok(stem.to_string());
        }
    }
    Err(ResearchError::template_refused(format!(
        "style file matching {} not found in venue kit",
        re.as_str()
    )))
}

const COMMON_CCFA_PKGS: &str = "\
\\usepackage{amsmath,amssymb,amsthm}\n\
\\usepackage{booktabs}\n\
\\usepackage{multirow}\n\
\\usepackage{graphicx}\n\
\\usepackage{subcaption}\n\
\\usepackage{placeins}\n\
\\usepackage{algorithm}\n\
\\usepackage{algorithmic}\n\
\\renewcommand{\\algorithmiccomment}[1]{\\hfill {\\scriptsize\\color{gray}// #1}}\n\
\\newtheorem{theorem}{Theorem}\n\
\\newtheorem{proposition}{Proposition}\n\
\\newtheorem{lemma}{Lemma}\n\
\\newtheorem{definition}{Definition}\n";

const FLOAT_HYGIENE_PREAMBLE: &str = "\
\\raggedbottom\n\
\\renewcommand{\\topfraction}{0.9}\n\
\\renewcommand{\\bottomfraction}{0.8}\n\
\\renewcommand{\\textfraction}{0.07}\n\
\\renewcommand{\\floatpagefraction}{0.85}\n\
\\renewcommand{\\dbltopfraction}{0.9}\n\
\\renewcommand{\\dblfloatpagefraction}{0.85}\n\
\\setcounter{topnumber}{3}\n\
\\setcounter{bottomnumber}{2}\n\
\\setcounter{totalnumber}{4}\n\
\\setcounter{dbltopnumber}{2}\n\
\\clubpenalty=10000\n\
\\widowpenalty=10000\n\
\\displaywidowpenalty=10000\n";

/// True when the venue belongs to the ACL / ARR family (ACL, ARR, EMNLP, NAACL, EACL, AACL, COLING).
pub fn venue_is_acl_family(venue_label: &str) -> bool {
    let lc = venue_label.to_lowercase();
    lc.contains("acl")
        || lc.contains("emnlp")
        || lc.contains("naacl")
        || lc.contains("eacl")
        || lc.contains("coling")
        || lc
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "arr")
}

/// Canonical venue family identifier derived from a venue label or slug.
pub fn venue_family_for_label(venue_label: &str) -> &'static str {
    let lc = venue_label.to_lowercase();
    if venue_is_acl_family(&lc) {
        "acl"
    } else if lc.contains("neurips") || lc.contains("nips") {
        "neurips"
    } else if lc.contains("icml") {
        "icml"
    } else if lc.contains("iclr") {
        "iclr"
    } else if lc.contains("colm") {
        "colm"
    } else if lc.contains("cvpr") || lc.contains("iccv") {
        "cvpr"
    } else if lc.contains("eccv") {
        "eccv"
    } else if lc.contains("aaai") {
        "aaai"
    } else if lc.contains("ijcai") {
        "ijcai"
    } else if lc.contains("kdd") || lc.contains("acmart") {
        "acmart"
    } else {
        "generic"
    }
}

/// Canonical `venue_catalog.json` venue slug extracted from a free-form label.
pub fn venue_slug_for_label(venue_label: &str) -> Option<&'static str> {
    let lc = venue_label.to_lowercase();
    if lc
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| t == "arr")
    {
        Some("arr")
    } else if lc.contains("eacl-srw") || (lc.contains("eacl") && lc.contains("srw")) {
        Some("eacl-srw")
    } else if lc.contains("naacl") {
        Some("naacl")
    } else if lc.contains("eacl") {
        Some("eacl")
    } else if lc.contains("emnlp") {
        Some("emnlp")
    } else if lc.contains("acl") {
        Some("acl")
    } else if lc.contains("neurips") || lc.contains("nips") {
        Some("neurips")
    } else if lc.contains("icml-workshop") || (lc.contains("icml") && lc.contains("workshop")) {
        Some("icml-workshop")
    } else if lc.contains("icml") {
        Some("icml")
    } else if lc.contains("iclr") {
        Some("iclr")
    } else if lc.contains("cvpr-workshop") || (lc.contains("cvpr") && lc.contains("workshop")) {
        Some("cvpr-workshop")
    } else if lc.contains("cvpr") {
        Some("cvpr")
    } else if lc.contains("iccv") {
        Some("iccv")
    } else if lc.contains("eccv") {
        Some("eccv")
    } else if lc.contains("aaai") {
        Some("aaai")
    } else if lc.contains("ijcai") {
        Some("ijcai")
    } else if lc.contains("colm") {
        Some("colm")
    } else if lc.contains("kdd") {
        Some("kdd")
    } else {
        None
    }
}

/// Extract a 4-digit year (or 2-digit suffix like `AAAI-27` / `IJCAI-27`) from a venue label.
pub fn parse_venue_year_from_label(venue_label: &str) -> Option<i64> {
    static RE_YEAR4: OnceLock<Regex> = OnceLock::new();
    let re4 = RE_YEAR4
        .get_or_init(|| Regex::new(r"\b(20\d{2})\b").expect("valid static regex: venue_year4"));
    if let Some(cap) = re4.captures(venue_label) {
        if let Ok(yr) = cap[1].parse::<i64>() {
            return Some(yr);
        }
    }
    static RE_YEAR2: OnceLock<Regex> = OnceLock::new();
    let re2 = RE_YEAR2.get_or_init(|| {
        Regex::new(r"(?i)\b(?:aaai|ijcai|icml|iclr|neurips|cvpr|acl|emnlp|colm)[-'](\d{2})\b")
            .expect("valid static regex: venue_year2")
    });
    if let Some(cap) = re2.captures(venue_label) {
        if let Ok(yr2) = cap[1].parse::<i64>() {
            return Some(2000 + yr2);
        }
    }
    None
}

/// True when the venue forbids appending `\appendix` inside the main submission PDF
/// (extra pages are strictly references/statements; supplementary material is separate).
pub fn venue_forbids_inline_appendix(venue_label: &str) -> bool {
    matches!(
        venue_family_for_label(venue_label),
        "aaai" | "ijcai" | "cvpr"
    )
}

/// True when the venue conventionally uses two-column layout (ICML, ACL, ARR, EMNLP, CVPR, ICCV, AAAI, IJCAI, KDD, SOSP, OSDI).
pub fn venue_is_two_column(venue_label: &str) -> bool {
    let lc = venue_label.to_lowercase();
    !(lc.contains("neurips")
        || lc.contains("nips")
        || lc.contains("iclr")
        || lc.contains("colm")
        || lc.contains("eccv"))
}

/// True when the venue conventionally uses author-year citations (ACL, ARR, EMNLP, NAACL, ICLR, ICML, AAAI, IJCAI, COLM).
pub fn venue_uses_author_year(venue_label: &str) -> bool {
    let lc = venue_label.to_lowercase();
    venue_is_acl_family(&lc)
        || lc.contains("iclr")
        || lc.contains("icml")
        || lc.contains("aaai")
        || lc.contains("ijcai")
        || lc.contains("colm")
}

/// Official exempt headings (do not count toward the main body page limit) for a venue/edition.
/// Reads `edition.exempt_sections.headings` directly when available (preserving AAAI's empty `[]`),
/// falling back only to official family defaults when no edition record is supplied.
pub fn venue_exempt_headings(venue_label: &str, edition: Option<&Value>) -> Vec<String> {
    if let Some(arr) = edition
        .and_then(|ed| ed.pointer("/exempt_sections/headings"))
        .and_then(Value::as_array)
    {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }
    match venue_family_for_label(venue_label) {
        "acl" => vec![
            "Limitations",
            "Ethical considerations",
            "Ethics Statement",
            "Acknowledgments",
            "Acknowledgements",
        ],
        "icml" => vec![
            "Impact Statement",
            "AI Disclosure Statement",
            "AI Use Statement",
            "Accessibility",
            "Software and Data",
            "Acknowledgements",
            "Acknowledgments",
        ],
        "neurips" => vec![
            "NeurIPS Paper Checklist",
            "Acknowledgments",
            "Acknowledgements",
        ],
        "iclr" => vec![
            "AI use statement",
            "Ethics statement",
            "Reproducibility statement",
            "Acknowledgments",
            "Acknowledgements",
        ],
        "colm" => vec![
            "Ethics Statement",
            "Reproducibility Statement",
            "Acknowledgments",
            "Acknowledgements",
        ],
        "cvpr" => vec!["LLM Usage Statement"],
        "aaai" => vec![],
        "ijcai" => vec![
            "Ethical Statement",
            "Acknowledgments",
            "Contribution Statement",
        ],
        _ => vec![
            "Impact Statement",
            "Ethics Statement",
            "Ethical Considerations",
            "Reproducibility Statement",
            "Acknowledgments",
            "Acknowledgements",
        ],
    }
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Required sections `(heading, todo_markers, note)` for a pinned edition and stage.
pub fn venue_required_sections(
    edition: Option<&Value>,
    venue_label: &str,
    stage: &str,
) -> Vec<(String, Vec<String>, Option<String>)> {
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else {
        stage.trim()
    };
    if let Some(arr) = edition
        .and_then(|ed| ed.get("required_sections"))
        .and_then(Value::as_array)
    {
        let mut out = Vec::new();
        for row in arr {
            if let Some(stages) = row.get("stages").and_then(Value::as_array) {
                if !stages.is_empty()
                    && !stages
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|s| s.eq_ignore_ascii_case(eff_stage))
                {
                    continue;
                }
            }
            let Some(heading) = row
                .get("heading")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let todos = row
                .get("todo_markers")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let note = row
                .get("note")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            out.push((heading.to_string(), todos, note));
        }
        return out;
    }
    if venue_is_acl_family(venue_label) {
        return vec![("Limitations".to_string(), Vec::new(), None)];
    }
    Vec::new()
}

/// Forbidden LaTeX packages declared by an edition in `venue_catalog.json` (e.g. AAAI-27's 21 packages).
pub fn venue_forbidden_packages(edition: Option<&Value>, _venue_label: &str) -> Vec<String> {
    edition
        .and_then(|ed| ed.get("forbidden_packages"))
        .and_then(Value::as_array)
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

/// Optional hard total page cap (including references) declared by an edition (e.g. AAAI/IJCAI = 9).
pub fn venue_max_total_pages(edition: Option<&Value>, stage: &str) -> Option<u64> {
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else {
        stage.trim()
    };
    edition
        .and_then(|ed| ed.get("max_total_pages"))
        .and_then(Value::as_object)
        .and_then(|m| {
            m.get(eff_stage)
                .or_else(|| m.get("submission"))
                .and_then(Value::as_u64)
        })
}

/// Single-authority body page limit resolver backed by `venue_catalog.json`.
pub fn venue_page_limit(
    edition: Option<&Value>,
    venue_label: &str,
    paper_type: Option<&str>,
    stage: &str,
) -> u64 {
    let is_acl = venue_is_acl_family(venue_label);
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else if stage.eq_ignore_ascii_case("final") {
        "camera_ready"
    } else {
        stage.trim()
    };
    let eff_paper_type = paper_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if is_acl { "long" } else { "regular" });

    if let Some(lim) = edition
        .and_then(|ed| ed.get("page_limits"))
        .and_then(Value::as_object)
        .and_then(|limits| {
            limits
                .get(eff_paper_type)
                .or_else(|| limits.values().next())
                .and_then(|st| {
                    st.get(eff_stage)
                        .or_else(|| st.get("submission"))
                        .and_then(Value::as_u64)
                })
        })
    {
        return lim;
    }

    match venue_family_for_label(venue_label) {
        "acl" => {
            let base = if eff_paper_type.eq_ignore_ascii_case("short") {
                4
            } else {
                8
            };
            if eff_stage == "camera_ready" {
                base + 1
            } else {
                base
            }
        }
        "neurips" | "iclr" | "colm" => {
            if eff_stage == "camera_ready" || eff_stage == "rebuttal" {
                10
            } else {
                9
            }
        }
        "aaai" | "ijcai" => 7,
        "icml" if eff_stage == "camera_ready" => 9,
        _ => 8,
    }
}

/// Place `\FloatBarrier\label{tofu-pipeline-body-end}` immediately before the earliest
/// post-conclusion section that is ACTUALLY exempt for `venue_label` / `edition`
/// (from `venue_catalog.json`), or `\appendix` (when inline appendix is allowed).
/// Crucially, `Limitations` is ONLY placed after the marker for ACL/ARR-family venues;
/// for NeurIPS/ICML/ICLR/COLM/CVPR/AAAI/IJCAI it remains inside the counted main body.
pub fn inject_body_end_marker_for_venue(
    body: &str,
    venue_label: &str,
    edition: Option<&Value>,
) -> String {
    if body.contains(BODY_END_LABEL) {
        return body.to_string();
    }
    static RE_CONCL: OnceLock<Regex> = OnceLock::new();
    let re_concl = RE_CONCL.get_or_init(|| {
        Regex::new(r"(?im)^\s*\\section\*?\{\s*(?:Conclusion|Conclusions|Discussion\s+and\s+Conclusion|Conclusion\s+and\s+Future\s+Work)\s*\}")
            .expect("valid static regex: section_conclusion")
    });
    static RE_SEC_HEAD: OnceLock<Regex> = OnceLock::new();
    let re_sec = RE_SEC_HEAD.get_or_init(|| {
        Regex::new(r"(?im)^\s*(?:\\section\*?(?:\[[^\]]*\])?\{\s*([^{}]+?)\s*\}|\\appendix\b)")
            .expect("valid static regex: section_heading_or_appendix")
    });

    let exempt_set: HashSet<String> = venue_exempt_headings(venue_label, edition)
        .into_iter()
        .map(|h| {
            h.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()
        })
        .collect();
    let allow_appendix_boundary = !venue_forbids_inline_appendix(venue_label);

    let search_from = re_concl
        .find_iter(body)
        .last()
        .map(|m| m.end())
        .unwrap_or(0);
    let marker = format!("\\FloatBarrier\n\\label{{{BODY_END_LABEL}}}\n");

    let mut insert_at: Option<usize> = None;
    for cap in re_sec.captures_iter(&body[search_from..]) {
        let Some(full) = cap.get(0) else { continue };
        let is_appendix = cap.get(1).is_none();
        if is_appendix {
            if allow_appendix_boundary {
                insert_at = Some(search_from + full.start());
                break;
            }
            continue;
        }
        let norm_heading = cap[1]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if exempt_set.contains(&norm_heading) {
            insert_at = Some(search_from + full.start());
            break;
        }
    }

    if let Some(pos) = insert_at {
        let before = body[..pos].trim_end();
        let after = body[pos..].trim_start();
        format!("{before}\n\n{marker}\n{after}")
    } else {
        format!("{}\n\n{marker}", body.trim_end())
    }
}

/// Legacy compatibility wrapper (defaults to ACL-family exempt headings).
/// Prefer `inject_body_end_marker_for_venue` whenever a target venue is known.
pub fn inject_body_end_marker(body: &str) -> String {
    inject_body_end_marker_for_venue(body, "acl", None)
}

fn plain_conference_body(
    venue_label: &str,
    edition: Option<&Value>,
    title: &str,
    authors: &str,
    abstract_: &str,
    body: &str,
    bib_style: &str,
    bibfile: &str,
) -> String {
    let style_line = if bib_style.is_empty() {
        String::new()
    } else {
        format!("\\bibliographystyle{{{bib_style}}}\n")
    };
    let marked_body = inject_body_end_marker_for_venue(body, venue_label, edition);
    format!(
        "\\title{{{title}}}\n\
         \\author{{{authors}}}\n\
         \\date{{}}\n\
         \\begin{{document}}\n\
         \\maketitle\n\
         \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
         {marked_body}\n\n\
         {style_line}\\bibliography{{{bibfile}}}\n\
         \\end{{document}}\n"
    )
}

/// Assemble a complete `main.tex` framed for an official CCF-A venue kit
/// (`acl`, `arr`, `emnlp`, `naacl`, `eacl`, `iclr`, `colm`, `neurips`, `icml`, `aaai`, `cvpr`, `ijcai`),
/// injecting `extra_preamble` (e.g. `figures::figure_preamble_packages`) and
/// placing `\label{tofu-pipeline-body-end}` immediately before the venue's official
/// post-conclusion exempt sections or References.
pub fn frame_main_tex(
    family: &str,
    kit: &Value,
    title: &str,
    authors: &str,
    abstract_: &str,
    body: &str,
    bibfile: &str,
    extra_preamble: &str,
) -> ResearchResult<String> {
    let stage = kit
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("submission");
    let is_final =
        stage.eq_ignore_ascii_case("camera_ready") || stage.eq_ignore_ascii_case("final");
    let is_rebuttal = stage.eq_ignore_ascii_case("rebuttal");
    let extra = if extra_preamble.trim().is_empty() {
        String::new()
    } else {
        format!("{extra_preamble}\n")
    };
    let fam_lc = family.trim().to_lowercase();
    let kit_edition = kit
        .pointer("/exempt_sections/headings")
        .is_some()
        .then_some(kit);
    match fam_lc.as_str() {
        "acl" | "arr" | "emnlp" | "naacl" | "eacl" | "eacl-srw" => {
            let opt = if is_final { "final" } else { "review" };
            let pre = format!(
                "\\documentclass[11pt]{{article}}\n\
                 \\usepackage[{opt}]{{acl}}\n\
                 \\usepackage{{times}}\n\
                 \\usepackage{{latexsym}}\n\
                 \\usepackage[T1]{{fontenc}}\n\
                 \\usepackage[utf8]{{inputenc}}\n\
                 \\usepackage{{microtype}}\n\
                 \\usepackage{{inconsolata}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(
                    &fam_lc,
                    kit_edition,
                    title,
                    authors,
                    abstract_,
                    body,
                    "",
                    bibfile
                )
            ))
        }
        "iclr" => {
            let style = find_style_stem(kit, re_iclr_style())?;
            let fin = if is_final { "\\iclrfinalcopy\n" } else { "" };
            let math_cmd = if kit
                .get("files")
                .and_then(Value::as_object)
                .is_some_and(|f| f.contains_key("math_commands.tex"))
            {
                "\\input{math_commands.tex}\n"
            } else {
                ""
            };
            let pre = format!(
                "\\documentclass{{article}}\n\
                 \\usepackage{{{style},times}}\n\
                 {math_cmd}\
                 \\usepackage{{microtype}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}\
                 \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
                 \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue]{{hyperref}}\n\
                 \\usepackage{{url}}\n\
                 {fin}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(
                    "iclr",
                    kit_edition,
                    title,
                    authors,
                    abstract_,
                    body,
                    &style,
                    bibfile
                )
            ))
        }
        "colm" => {
            let style = find_style_stem(kit, re_colm_style())?;
            let opt = if is_final { "final" } else { "submission" };
            let pre = format!(
                "\\documentclass{{article}}\n\
                 \\usepackage[{opt}]{{{style}}}\n\
                 \\usepackage{{microtype}}\n\
                 \\usepackage{{hyperref}}\n\
                 \\usepackage{{url}}\n\
                 \\usepackage{{lineno}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(
                    "colm",
                    kit_edition,
                    title,
                    authors,
                    abstract_,
                    body,
                    &style,
                    bibfile
                )
            ))
        }
        "neurips" => {
            let style = find_style_stem(kit, re_neurips_style())?;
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
                "\\documentclass{{article}}\n\
                 \\usepackage[{opts}]{{{style}}}\n\
                 \\usepackage[utf8]{{inputenc}}\n\
                 \\usepackage[T1]{{fontenc}}\n\
                 \\usepackage{{microtype}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}\
                 \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
                 \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue]{{hyperref}}\n\
                 \\usepackage{{url}}\n"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(
                    "neurips",
                    kit_edition,
                    title,
                    authors,
                    abstract_,
                    body,
                    "plainnat",
                    bibfile
                )
            ))
        }
        "icml" => {
            let style = find_style_stem(kit, re_icml_style())?;
            let opt = if is_final { "[accepted]" } else { "" };
            let running_title = kit
                .get("running_title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(title);
            let marked_body = inject_body_end_marker_for_venue(body, "icml", kit_edition);
            Ok(format!(
                "\\documentclass{{article}}\n\
                 \\usepackage{{microtype}}\n\
                 \\usepackage{{hyperref}}\n\
                 \\usepackage{opt}{{{style}}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}\
                 \\icmltitlerunning{{{running_title}}}\n\
                 \\begin{{document}}\n\
                 \\twocolumn[\n\
                   \\icmltitle{{{title}}}\n\
                   \\begin{{icmlauthorlist}}\n\
                     \\icmlauthor{{{authors}}}{{anon}}\n\
                   \\end{{icmlauthorlist}}\n\
                   \\icmlaffiliation{{anon}}{{Anonymous Institution}}\n\
                   \\icmlcorrespondingauthor{{{authors}}}{{anonymous@example.com}}\n\
                   \\vskip 0.3in\n\
                 ]\n\
                 \\printAffiliationsAndNotice{{}}\n\
                 \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
                 {marked_body}\n\n\
                 \\bibliography{{{bibfile}}}\n\
                 \\bibliographystyle{{{style}}}\n\
                 \\end{{document}}\n"
            ))
        }
        "aaai" => {
            let style = find_style_stem(kit, re_aaai_style())?;
            let opt = if is_final { "" } else { "[submission]" };
            let marked_body = inject_body_end_marker_for_venue(body, "aaai", kit_edition);
            Ok(format!(
                "\\documentclass[letterpaper]{{article}}\n\
                 \\usepackage{opt}{{{style}}}\n\
                 \\usepackage[hyphens]{{url}}\n\
                 \\usepackage{{graphicx}}\n\
                 \\urlstyle{{rm}}\n\
                 \\def\\UrlFont{{\\rm}}\n\
                 \\usepackage{{natbib}}\n\
                 \\usepackage{{caption}}\n\
                 \\frenchspacing\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}\
                 \\title{{{title}}}\n\
                 \\author{{{authors}}}\n\
                 \\affiliations{{}}\n\
                 \\begin{{document}}\n\
                 \\maketitle\n\
                 \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
                 {marked_body}\n\n\
                 \\bibliography{{{bibfile}}}\n\
                 \\end{{document}}\n"
            ))
        }
        "cvpr" => {
            let year = match kit.get("year") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => "2027".to_string(),
            };
            let opt = if is_final {
                ""
            } else if is_rebuttal {
                "[rebuttal]"
            } else {
                "[review]"
            };
            let preamble_input = if kit
                .get("files")
                .and_then(Value::as_object)
                .is_some_and(|f| f.contains_key("preamble.tex"))
            {
                "\\input{preamble}\n"
            } else {
                ""
            };
            let paper_id_def = if is_final {
                ""
            } else {
                "\\def\\paperID{*****}\n"
            };
            let marked_body = inject_body_end_marker_for_venue(body, "cvpr", kit_edition);
            Ok(format!(
                "\\documentclass[10pt,twocolumn,letterpaper]{{article}}\n\
                 \\usepackage{opt}{{cvpr}}\n\
                 {preamble_input}\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}{extra}\
                 \\definecolor{{cvprblue}}{{rgb}}{{0.21,0.49,0.74}}\n\
                 \\usepackage[pagebackref,breaklinks,colorlinks,allcolors=cvprblue]{{hyperref}}\n\
                 {paper_id_def}\
                 \\def\\confName{{CVPR}}\n\
                 \\def\\confYear{{{year}}}\n\
                 \\title{{{title}}}\n\
                 \\author{{{authors}}}\n\
                 \\begin{{document}}\n\
                 \\maketitle\n\
                 \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
                 {marked_body}\n\n\
                 {{\\small\n\\bibliographystyle{{ieeenat_fullname}}\n\\bibliography{{{bibfile}}}\n}}\n\
                 \\end{{document}}\n"
            ))
        }
        "ijcai" => {
            let style = find_style_stem(kit, re_ijcai_style())?;
            let pre = format!(
                "\\documentclass{{article}}\n\
                 \\pdfpagewidth=8.5in\n\
                 \\pdfpageheight=11in\n\
                 \\usepackage{{{style}}}\n\
                 \\usepackage{{times}}\n\
                 \\usepackage{{soul}}\n\
                 \\usepackage{{url}}\n\
                 \\usepackage[hidelinks]{{hyperref}}\n\
                 \\usepackage[utf8]{{inputenc}}\n\
                 \\usepackage[small]{{caption}}\n\
                 {COMMON_CCFA_PKGS}{FLOAT_HYGIENE_PREAMBLE}\
                 \\providecommand{{\\citep}}[1]{{\\cite{{#1}}}}\n\
                 \\providecommand{{\\citet}}[1]{{\\newcite{{#1}}}}\n\
                 \\providecommand{{\\citealp}}[1]{{\\cite{{#1}}}}\n\
                 {extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(
                    "ijcai",
                    kit_edition,
                    title,
                    authors,
                    abstract_,
                    body,
                    "named",
                    bibfile
                )
            ))
        }
        _ => Err(ResearchError::template_refused(format!(
            "no fresh-paper frame for the {family} kit"
        ))),
    }
}

/// Publication-grade CCF-A conference fallback frame (used when no external
/// official `.sty` archive is attached or in offline verification).
/// Produces authentic ACL A4 11pt two-column layout for ACL/ARR/EMNLP/NAACL/EACL
/// (matching `venue_catalog.json` `acl-2027` measured dimensions: 16.0cm textwidth,
/// 24.7cm textheight, 0.6cm columnsep, left-column abstract, `inconsolata`, `microtype`,
/// official `darkblue` links, centered footer page numbers, and float fraction hygiene),
/// authentic 5.5in single-column geometry for NeurIPS/ICLR/COLM, AAAI-compliant
/// no-forbidden-package fallback for AAAI, and clean ICML/CVPR/IJCAI typography.
pub fn frame_fallback_ccfa_tex(
    venue_label: &str,
    title: &str,
    authors: &str,
    abstract_: &str,
    body: &str,
    bib_block: &str,
    extra_preamble: &str,
    two_column: bool,
) -> String {
    let extra = if extra_preamble.trim().is_empty() {
        String::new()
    } else {
        format!("{extra_preamble}\n")
    };
    let bib_supports_authoryear = bib_block.contains("plainnat")
        || bib_block.contains("abbrvnat")
        || bib_block.contains("unsrtnat")
        || bib_block.contains("acl_natbib")
        || bib_block.contains("icml")
        || bib_block.contains("iclr")
        || bib_block.contains("colm")
        || bib_block.contains("aaai")
        || bib_block.contains("\\bibitem[");
    let natbib_opt = if venue_uses_author_year(venue_label) && bib_supports_authoryear {
        "authoryear,round"
    } else {
        "numbers,sort&compress"
    };
    let family = venue_family_for_label(venue_label);
    let marked_body = inject_body_end_marker_for_venue(body, venue_label, None);

    // Authentic ACL / ARR / EMNLP / NAACL / EACL fallback matching official `acl.sty` geometry.
    if venue_is_acl_family(venue_label) && two_column {
        let is_anonymous = authors.to_lowercase().contains("anonymous");
        let lineno_pkg = if is_anonymous {
            "\\usepackage[switch]{lineno}\n"
        } else {
            ""
        };
        let lineno_start = if is_anonymous { "\\linenumbers\n" } else { "" };
        // A second output routine would interfere with review line numbers.
        let balance = if is_anonymous || extra.contains("{balance}") || extra.contains("{flushend}")
        {
            ""
        } else {
            "\\IfFileExists{flushend.sty}{\\usepackage{flushend}}{}\n"
        };
        return format!(
            "\\documentclass[11pt,twocolumn,a4paper]{{article}}\n\
             \\usepackage[utf8]{{inputenc}}\n\
             \\usepackage[T1]{{fontenc}}\n\
             \\usepackage{{times}}\n\
             \\usepackage{{latexsym}}\n\
             \\usepackage{{inconsolata}}\n\
             \\usepackage[a4paper,columnsep=0.6cm,margin=2.5cm]{{geometry}}\n\
             {balance}\
             \\usepackage{{microtype}}\n\
             \\usepackage[{natbib_opt}]{{natbib}}\n\
             \\usepackage[font=small,labelfont=bf,skip=5pt]{{caption}}\n\
             {lineno_pkg}\
             {COMMON_CCFA_PKGS}\
             {FLOAT_HYGIENE_PREAMBLE}\
             {extra}\
             \\definecolor{{darkblue}}{{rgb}}{{0, 0, 0.5}}\n\
             \\usepackage[colorlinks=true,citecolor=darkblue,linkcolor=darkblue,urlcolor=darkblue,breaklinks=true]{{hyperref}}\n\
             \\pagestyle{{plain}}\n\
             \\title{{\\vspace{{-0.8em}}\\Large\\bfseries {title}}}\n\
             \\author{{\\normalsize\\bfseries {authors}}}\n\
             \\date{{}}\n\
             \\begin{{document}}\n\
             {lineno_start}\
             \\maketitle\n\
             \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
             {marked_body}\n\n\
             {bib_block}\n\
             \\end{{document}}\n"
        );
    }

    // AAAI forbids hyperref, titlesec, balance, flushend, float, etc. Keep offline fallback AAAI-clean.
    if family == "aaai" {
        return format!(
            "\\documentclass[10pt,twocolumn,letterpaper]{{article}}\n\
             \\usepackage[utf8]{{inputenc}}\n\
             \\usepackage[T1]{{fontenc}}\n\
             \\usepackage{{times}}\n\
             \\usepackage[top=0.75in,bottom=1.25in,left=0.75in,right=0.75in,columnsep=0.375in]{{geometry}}\n\
             \\usepackage{{microtype}}\n\
             \\usepackage[hyphens]{{url}}\n\
             \\usepackage[{natbib_opt}]{{natbib}}\n\
             \\usepackage[font=small,labelfont=bf,skip=5pt]{{caption}}\n\
             \\frenchspacing\n\
             {COMMON_CCFA_PKGS}\
             {FLOAT_HYGIENE_PREAMBLE}\
             {extra}\
             \\pagestyle{{plain}}\n\
             \\title{{\\Large\\bfseries {title}}}\n\
             \\author{{\\normalsize {authors}}}\n\
             \\date{{}}\n\
             \\begin{{document}}\n\
             \\maketitle\n\
             \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
             {marked_body}\n\n\
             {bib_block}\n\
             \\end{{document}}\n"
        );
    }

    let col_opt = if two_column {
        "10pt,twocolumn,letterpaper"
    } else {
        "10pt,letterpaper"
    };
    // Match official NeurIPS/ICLR/COLM 5.5in (397.5pt) text block when single-column so
    // offline fallback page counts match the real submission template faithfully.
    let geom = if two_column {
        "top=0.88in,bottom=0.92in,left=0.72in,right=0.72in,columnsep=0.26in"
    } else if matches!(family, "neurips" | "iclr" | "colm") {
        "top=1.0in,bottom=1.0in,left=1.5in,right=1.5in"
    } else {
        "top=0.95in,bottom=0.95in,left=1.05in,right=1.05in"
    };
    let header_tag = if venue_label.trim().is_empty() {
        "Conference Preprint".to_string()
    } else {
        venue_label.trim().replace(['{', '}', '\\', '%', '_'], " ")
    };
    let abstract_block = if two_column {
        format!(
            "\\twocolumn[\n\
             \\begin{{@twocolumnfalse}}\n\
             \\maketitle\n\
             \\vspace{{-1.0em}}\n\
             \\begin{{center}}\n\
             \\begin{{minipage}}{{0.92\\textwidth}}\n\
             \\small\\noindent\\textbf{{Abstract.}} {abstract_}\n\
             \\end{{minipage}}\n\
             \\end{{center}}\n\
             \\vspace{{1.0em}}\n\
             \\end{{@twocolumnfalse}}\n\
             ]\n"
        )
    } else {
        format!(
            "\\maketitle\n\
             \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n"
        )
    };

    format!(
        "\\documentclass[{col_opt}]{{article}}\n\
         \\usepackage[utf8]{{inputenc}}\n\
         \\usepackage[T1]{{fontenc}}\n\
         \\usepackage{{times}}\n\
         \\usepackage[{geom}]{{geometry}}\n\
         \\usepackage{{microtype}}\n\
         \\usepackage{{titlesec}}\n\
         \\usepackage{{fancyhdr}}\n\
         \\usepackage[{natbib_opt}]{{natbib}}\n\
         \\usepackage[font=small,labelfont=bf,skip=5pt]{{caption}}\n\
         {COMMON_CCFA_PKGS}\
         {FLOAT_HYGIENE_PREAMBLE}\
         {extra}\
         \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
         \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue,breaklinks=true]{{hyperref}}\n\
         \\titlespacing*{{\\section}}{{0pt}}{{1.1ex plus 0.3ex minus 0.1ex}}{{0.6ex plus 0.1ex}}\n\
         \\titlespacing*{{\\subsection}}{{0pt}}{{0.9ex plus 0.2ex minus 0.1ex}}{{0.4ex plus 0.1ex}}\n\
         \\titlespacing*{{\\paragraph}}{{0pt}}{{0.65ex plus 0.15ex minus 0.1ex}}{{0.6em}}\n\
         \\titleformat{{\\section}}{{\\large\\bfseries}}{{\\thesection}}{{0.6em}}{{}}\n\
         \\titleformat{{\\subsection}}{{\\normalsize\\bfseries}}{{\\thesubsection}}{{0.5em}}{{}}\n\
         \\pagestyle{{fancy}}\n\
         \\fancyhf{{}}\n\
         \\fancyhead[L]{{\\footnotesize\\color{{gray}} {header_tag}}}\n\
         \\fancyhead[R]{{\\footnotesize\\color{{gray}} \\thepage}}\n\
         \\renewcommand{{\\headrulewidth}}{{0.3pt}}\n\
         \\setlength{{\\headheight}}{{13pt}}\n\
         \\title{{\\vspace{{-1.2em}}\\Large\\bfseries {title}}}\n\
         \\author{{\\normalsize {authors}}}\n\
         \\date{{}}\n\
         \\begin{{document}}\n\
         {abstract_block}\n\
         {marked_body}\n\n\
         {bib_block}\n\
         \\end{{document}}\n"
    )
}

pub(crate) fn strip_tex_comments_for_conformance(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

fn acl_package_options(clean: &str) -> Option<&str> {
    static RE_ACL_OPT: OnceLock<Regex> = OnceLock::new();
    let re_acl = RE_ACL_OPT.get_or_init(|| {
        Regex::new(r"\\usepackage\s*(?:\[([^\]]*)\])?\s*\{acl\}")
            .expect("valid static regex: acl_opt")
    });
    let preamble = clean
        .split_once(r"\begin{document}")
        .map_or(clean, |(p, _)| p);
    let cap = re_acl.captures(preamble)?;
    Some(cap.get(1).map_or("", |m| m.as_str()))
}

/// Layout evidence for imported projects without a ToFu frame or venue metadata.
pub fn uses_acl_review_layout(source: &str) -> bool {
    let clean = strip_tex_comments_for_conformance(source);
    acl_package_options(&clean).is_some_and(|options| {
        let mut tokens = options.split(',').map(str::trim);
        tokens.clone().any(|t| t == "review") && !tokens.any(|t| matches!(t, "final" | "preprint"))
    })
}

/// Resolve a venue label (e.g. `"ICML 2027"`, `"ARR"`, `"NeurIPS 2026"`, `"AAAI-27"`) to
/// `(effective_edition, exact_pinned_match)`. `exact_pinned_match` is `true` only when the
/// requested year matches a `pinned` edition (or the edition is rolling / no year was specified),
/// so year-specific pinned rules are never falsely projected onto historical/unpinned years.
pub fn resolve_label_edition_match(venue_label: &str, catalogue: &Value) -> Option<(Value, bool)> {
    let venue_key = venue_slug_for_label(venue_label)?;
    let rows = editions(Some(venue_key), catalogue);
    if rows.is_empty() {
        return None;
    }
    if let Some(yr) = parse_venue_year_from_label(venue_label) {
        if let Some(exact) = rows
            .iter()
            .find(|r| r.get("year").and_then(Value::as_i64) == Some(yr))
        {
            let status = exact.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "pinned" {
                return Some((exact.clone(), true));
            }
            // If unverified/not_released and has a pinned draft_fallback, return the fallback
            // for structural lookup while marking exact_pinned_match = false.
            if let Some(fb_id) = exact.get("draft_fallback").and_then(Value::as_str) {
                if let Ok(fb) = edition(fb_id, catalogue) {
                    return Some((fb, false));
                }
            }
            return Some((exact.clone(), false));
        }
        // Requested year is not in the catalogue (e.g. historical "ICML 2026"): return the
        // family's latest pinned edition for fallback geometry/limit hints, NOT exact year match.
        return rows
            .iter()
            .find(|r| r.get("status").and_then(Value::as_str) == Some("pinned"))
            .or_else(|| rows.first())
            .cloned()
            .map(|ed| (ed, false));
    }
    // No year in label (e.g. "ARR", "ICLR"): prefer rolling or latest pinned edition.
    if let Some(rolling) = rows.iter().find(|r| {
        r.get("year").is_none_or(Value::is_null)
            && r.get("status").and_then(Value::as_str) == Some("pinned")
    }) {
        return Some((rolling.clone(), true));
    }
    rows.iter()
        .find(|r| r.get("status").and_then(Value::as_str) == Some("pinned"))
        .map(|ed| (ed.clone(), true))
        .or_else(|| rows.first().cloned().map(|ed| (ed, false)))
}

pub fn resolve_catalog_edition_for_label(venue_label: &str, catalogue: &Value) -> Option<Value> {
    resolve_label_edition_match(venue_label, catalogue).map(|(ed, _)| ed)
}

/// Resolve an edition from either a strict venue slug (`"icml"`, `year = 2027`) or a combined
/// human label (`"ICML 2027"`, `"ARR"`, `"NeurIPS 2026"`, `"AAAI-27"`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_edition_flexible(
    venue_or_label: &str,
    year: Option<&Value>,
    track: Option<&str>,
    paper_type: Option<&str>,
    stage: &str,
    draft_on: Option<&str>,
    catalogue: &Value,
) -> ResearchResult<Value> {
    let trimmed = venue_or_label.trim();
    let slug = venue_slug_for_label(trimmed).unwrap_or(trimmed);
    let parsed_year = match year {
        None | Some(Value::Null) => parse_venue_year_from_label(trimmed).map(|y| json!(y)),
        Some(Value::String(s)) if s.trim().is_empty() => {
            parse_venue_year_from_label(trimmed).map(|y| json!(y))
        }
        Some(other) => Some(other.clone()),
    };
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else if stage.eq_ignore_ascii_case("final") {
        "camera_ready"
    } else {
        stage.trim()
    };
    resolve_edition(
        slug,
        parsed_year.as_ref(),
        track,
        paper_type,
        eff_stage,
        draft_on,
        catalogue,
    )
}

/// Extract active `(package_name, options_tokens)` pairs from `\usepackage` and `\RequirePackage`
/// directives inside the preamble of `clean_tex` (comments already stripped).
pub fn extract_loaded_packages(clean_tex: &str) -> Vec<(String, Vec<String>)> {
    static RE_PKG: OnceLock<Regex> = OnceLock::new();
    let re = RE_PKG.get_or_init(|| {
        Regex::new(r"\\(?:usepackage|RequirePackage)\s*(?:\[([^\]]*)\])?\s*\{([^}]+)\}")
            .expect("valid static regex: usepackage")
    });
    let preamble = clean_tex
        .split_once(r"\begin{document}")
        .map_or(clean_tex, |(p, _)| p);
    let mut out = Vec::new();
    for cap in re.captures_iter(preamble) {
        let opts: Vec<String> = cap
            .get(1)
            .map(|m| {
                m.as_str()
                    .split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        for pkg in cap[2].split(',') {
            let name = pkg.trim();
            if !name.is_empty() {
                out.push((name.to_string(), opts.clone()));
            }
        }
    }
    out
}

/// Infer which venue family a loaded `.sty` package stem belongs to, if any.
pub fn style_package_venue_family(pkg: &str) -> Option<&'static str> {
    let lc = pkg.trim().to_ascii_lowercase();
    if lc == "acl" || lc.starts_with("acl20") || lc.starts_with("emnlp") || lc.starts_with("naacl")
    {
        Some("acl")
    } else if lc.starts_with("icml") {
        Some("icml")
    } else if lc.starts_with("neurips_") || lc.starts_with("nips_") {
        Some("neurips")
    } else if lc.starts_with("iclr") {
        Some("iclr")
    } else if lc.starts_with("colm") {
        Some("colm")
    } else if lc == "cvpr" || lc == "iccv" {
        Some("cvpr")
    } else if lc == "eccv" {
        Some("eccv")
    } else if lc.starts_with("aaai") {
        Some("aaai")
    } else if lc.starts_with("ijcai") {
        Some("ijcai")
    } else {
        None
    }
}

fn normalize_tex_source_key(raw: &str) -> String {
    let mut key = raw.trim().trim_matches('"').replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    let lower = key.to_ascii_lowercase();
    for ext in [".tex", ".ltx"] {
        if lower.ends_with(ext) {
            key.truncate(key.len() - ext.len());
            break;
        }
    }
    key
}

fn re_tex_input_directive() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:input|include|subfile)\b\s*\{([^{}]+)\}")
            .expect("valid static regex: tex_input")
    })
}

fn build_section_lookup(all_section_sources: &[(String, String)]) -> HashMap<String, usize> {
    let mut lookup = HashMap::new();
    for (idx, (name, _)) in all_section_sources.iter().enumerate() {
        let key = normalize_tex_source_key(name);
        if key.is_empty() {
            continue;
        }
        lookup.entry(key.clone()).or_insert(idx);
        if let Some(base) = key.rsplit('/').next() {
            if base != key && !base.is_empty() {
                lookup.entry(base.to_owned()).or_insert(idx);
            }
        }
    }
    lookup
}

fn expand_tex_directives(
    text: &str,
    sources: &[(String, String)],
    lookup: &HashMap<String, usize>,
    consumed: &mut [bool],
    active: &mut HashSet<usize>,
    depth: usize,
) -> String {
    if depth >= 32 {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for cap in re_tex_input_directive().captures_iter(text) {
        let Some(full) = cap.get(0) else { continue };
        out.push_str(&text[cursor..full.start()]);
        cursor = full.end();
        let key = normalize_tex_source_key(cap.get(1).map_or("", |m| m.as_str()));
        let target = lookup.get(&key).copied().or_else(|| {
            key.rsplit('/')
                .next()
                .and_then(|base| lookup.get(base).copied())
        });
        match target {
            Some(idx) if !active.contains(&idx) => {
                consumed[idx] = true;
                active.insert(idx);
                let body = strip_tex_comments_for_conformance(&sources[idx].1);
                let expanded =
                    expand_tex_directives(&body, sources, lookup, consumed, active, depth + 1);
                out.push_str(&expanded);
                active.remove(&idx);
            }
            _ => out.push_str(full.as_str()),
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// Reconstruct logical document order by expanding `\input`/`\include`/
/// `\subfile` directives in `main_clean` from the supplied section sources
/// (cycle-safe, depth-bounded). Any section source not consumed by expansion
/// (the legacy `(name, body)` contract) is appended afterwards so existing
/// callers without `\input` directives keep their exact behavior.
pub(crate) fn assemble_document_order(
    main_clean: &str,
    main_raw: &str,
    all_section_sources: &[(String, String)],
) -> String {
    let lookup = build_section_lookup(all_section_sources);
    let mut consumed = vec![false; all_section_sources.len()];
    let mut active = HashSet::new();
    let mut combined = expand_tex_directives(
        main_clean,
        all_section_sources,
        &lookup,
        &mut consumed,
        &mut active,
        0,
    );
    for (idx, (name, body)) in all_section_sources.iter().enumerate() {
        if consumed[idx] {
            continue;
        }
        if body == main_raw {
            continue;
        }
        let clean = strip_tex_comments_for_conformance(body);
        let expanded = expand_tex_directives(
            &clean,
            all_section_sources,
            &lookup,
            &mut consumed,
            &mut active,
            0,
        );
        combined.push_str(&format!("\n% --- {name} ---\n"));
        combined.push_str(&expanded);
    }
    combined
}

/// Deterministic hard venue conformance gate driven directly by `venue_catalog.json`
/// across all pinned CCF-A venue families (ACL/ARR, NeurIPS, ICML, ICLR, COLM, CVPR, AAAI, IJCAI).
///
/// Checks:
/// - Official page limit (measured at `\label{tofu-pipeline-body-end}` before venue-exempt sections)
///   and `max_total_pages` (AAAI / IJCAI)
/// - Two-column vs single-column layout symmetry and ACL 11pt font class
/// - Wrong-venue / stale-year style packages and leftover sections/commands from prior submissions
///   (e.g. `NeurIPS Paper Checklist`, `\iclrfinalcopy`, `\icmltitle`, `\def\confName{CVPR}`)
/// - Catalog-driven `modes` options/commands, `forbidden_packages` (AAAI's 21 packages),
///   `required_sections` & `todo_markers` (ACL Limitations, ICML Impact + AI Disclosure,
///   NeurIPS Checklist, ICLR AI use statement, CVPR LLM Usage Statement), forbidden sections
///   (IJCAI Contribution Statement), and no-inline-appendix rules (AAAI/IJCAI/CVPR)
/// - Ban on desk-reject layout tampering (`\baselinestretch`, `\linespread`, negative `\vspace`,
///   `geometry` override over official style files)
/// - Double-blind anonymity (review/submission options, no `Acknowledgments`, no non-anonymous
///   repo URLs or grant disclosures, official PDF anonymity banners)
/// - Zero Overfull hbox/vbox, zero float-too-large warnings, and valid `figure*`/`table*` specifiers
#[allow(clippy::too_many_arguments)]
pub fn audit_venue_conformance(
    venue_label: &str,
    stage: &str,
    paper_type: Option<&str>,
    main_tex: &str,
    all_section_sources: &[(String, String)],
    compile_qa: Option<&Value>,
    pdf_text: Option<&str>,
    catalogue: &Value,
) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut checks: Map<String, Value> = Map::new();

    let is_acl = venue_is_acl_family(venue_label);
    let target_family = venue_family_for_label(venue_label);
    let eff_stage = if stage.trim().is_empty() {
        "submission"
    } else if stage.eq_ignore_ascii_case("final") {
        "camera_ready"
    } else {
        stage.trim()
    };
    let is_submission = eff_stage.eq_ignore_ascii_case("submission");
    let is_rebuttal = eff_stage.eq_ignore_ascii_case("rebuttal");
    let is_blind_stage = is_submission || is_rebuttal;
    let edition_match = resolve_label_edition_match(venue_label, catalogue);
    let edition = edition_match.as_ref().map(|(ed, _)| ed.clone());
    let exact_pinned_match = edition_match.as_ref().is_some_and(|(_, exact)| *exact);
    let eff_paper_type = paper_type
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(if is_acl { "long" } else { "regular" });

    let page_limit = venue_page_limit(
        edition.as_ref(),
        venue_label,
        Some(eff_paper_type),
        eff_stage,
    );
    let max_total_pages = if exact_pinned_match {
        venue_max_total_pages(edition.as_ref(), eff_stage)
    } else {
        None
    };

    let double_blind = edition
        .as_ref()
        .and_then(|ed| {
            ed.pointer("/anonymity/double_blind")
                .and_then(Value::as_bool)
        })
        .unwrap_or(true);
    let forbid_ack = edition
        .as_ref()
        .and_then(|ed| {
            ed.pointer("/anonymity/forbid_acknowledgements")
                .and_then(Value::as_bool)
        })
        .unwrap_or(is_acl);

    let main_clean = strip_tex_comments_for_conformance(main_tex);
    let combined = assemble_document_order(&main_clean, main_tex, all_section_sources);
    let loaded_pkgs = extract_loaded_packages(&main_clean);

    // 1. Official style file, wrong-venue style detection, & column-layout symmetry
    let uses_acl_sty = loaded_pkgs.iter().any(|(p, _)| p == "acl");
    let main_style_stem = edition
        .as_ref()
        .and_then(|ed| ed.get("main_style_file").and_then(Value::as_str))
        .and_then(|s| s.strip_suffix(".sty"))
        .map(str::to_string);
    let loaded_official_style = main_style_stem.as_deref().and_then(|stem| {
        loaded_pkgs
            .iter()
            .find(|(p, _)| p.eq_ignore_ascii_case(stem))
            .cloned()
    });
    let uses_official_style = loaded_official_style.is_some();

    // Detect stale/mismatched venue style packages left over from a prior conference submission.
    for (pkg, _) in &loaded_pkgs {
        if let Some(pkg_family) = style_package_venue_family(pkg) {
            if target_family != "generic" && pkg_family != target_family {
                errors.push(format!(
                    "venue.wrong-template: loaded style package \\usepackage{{{pkg}}} belongs to {pkg_family}, not target venue {venue_label} ({target_family}); switch template cleanly via `paper_switch_venue`"
                ));
            } else if exact_pinned_match {
                if let Some(expected_stem) = main_style_stem.as_deref() {
                    if !pkg.eq_ignore_ascii_case(expected_stem) {
                        if let Some(pat) = edition
                            .as_ref()
                            .and_then(|ed| ed.get("style_pattern").and_then(Value::as_str))
                        {
                            if let Ok(re_pat) = Regex::new(&format!("^(?:{pat})$")) {
                                if re_pat.is_match(pkg) {
                                    errors.push(format!(
                                        "venue.wrong-year-template: loaded style package \\usepackage{{{pkg}}} does not match pinned edition {venue_label} style `{expected_stem}.sty`"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let docclass_header = main_clean
        .split_once(r"\begin{document}")
        .map_or(main_clean.as_str(), |(p, _)| p);
    let uses_two_col = uses_acl_sty
        || docclass_header.contains("twocolumn")
        || loaded_pkgs.iter().any(|(p, _)| {
            matches!(
                style_package_venue_family(p),
                Some("acl" | "icml" | "cvpr" | "aaai" | "ijcai")
            )
        });
    let target_two_col = venue_is_two_column(venue_label);
    if target_two_col && !uses_two_col {
        errors.push(format!(
            "venue.layout: {venue_label} requires two-column layout (missing official two-column style or twocolumn document option)"
        ));
    } else if !target_two_col && target_family != "generic" && uses_two_col {
        errors.push(format!(
            "venue.layout: {venue_label} is single-column, but main.tex still activates two-column layout (twocolumn option or two-column venue style)"
        ));
    }
    if is_acl && !main_clean.contains("11pt") {
        errors.push(
            "venue.acl-font-size: ACL/ARR official formatting requires 11pt (\\documentclass[11pt]{article})"
                .to_string(),
        );
    }
    checks.insert("two_column".into(), json!(uses_two_col));
    checks.insert("target_two_column".into(), json!(target_two_col));
    checks.insert("uses_official_acl_sty".into(), json!(uses_acl_sty));
    checks.insert("uses_official_style".into(), json!(uses_official_style));
    checks.insert("exact_pinned_match".into(), json!(exact_pinned_match));

    // 1b. Stale cross-venue command & section residue detection (catches incomplete manual ports!)
    if target_family != "generic" {
        if target_family != "neurips" {
            static RE_NEURIPS_CL: OnceLock<Regex> = OnceLock::new();
            let re = RE_NEURIPS_CL.get_or_init(|| {
                Regex::new(r"(?i)\\section\*?\{\s*NeurIPS\s+Paper\s+Checklist\s*\}")
                    .expect("neurips checklist regex")
            });
            if re.is_match(&combined) {
                errors.push(format!(
                    "venue.stale-residue: leftover 'NeurIPS Paper Checklist' section found in {venue_label} manuscript; remove/archive prior-venue checklist before submitting"
                ));
            }
        }
        if target_family != "iclr" && main_clean.contains("\\iclrfinalcopy") {
            errors.push(format!(
                "venue.stale-residue: leftover \\iclrfinalcopy command found in {venue_label} manuscript"
            ));
        }
        if target_family != "icml"
            && (main_clean.contains("\\icmltitle{")
                || main_clean.contains("\\icmltitlerunning{")
                || main_clean.contains("\\printAffiliationsAndNotice"))
        {
            errors.push(format!(
                "venue.stale-residue: leftover ICML macros (\\icmltitle/\\icmltitlerunning/\\printAffiliationsAndNotice) found in {venue_label} manuscript"
            ));
        }
        if target_family != "cvpr" && main_clean.contains("\\def\\confName{CVPR}") {
            errors.push(format!(
                "venue.stale-residue: leftover CVPR \\def\\confName{{CVPR}} directive found in {venue_label} manuscript"
            ));
        }
        if let Some(ptxt) = pdf_text {
            for (banner, banner_family) in [
                ("Anonymous ACL submission", "acl"),
                ("Anonymous CVPR submission", "cvpr"),
            ] {
                if banner_family != target_family && ptxt.contains(banner) {
                    errors.push(format!(
                        "venue.stale-residue: compiled PDF still prints prior-venue banner {banner:?} inside a {venue_label} submission"
                    ));
                }
            }
        }
    }

    // 1c. Catalog-driven forbidden packages (e.g. AAAI's 21 forbidden packages)
    let forbidden_pkgs = if exact_pinned_match || target_family == "aaai" {
        venue_forbidden_packages(edition.as_ref(), venue_label)
    } else {
        Vec::new()
    };
    let forbidden_pkg_set: HashSet<String> = forbidden_pkgs
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if !forbidden_pkg_set.is_empty() {
        let mut found_forbidden = Vec::new();
        for (pkg, _) in &loaded_pkgs {
            let plc = pkg.to_ascii_lowercase();
            if forbidden_pkg_set.contains(&plc) {
                // In offline fallback (without official aaai*.sty), geometry sets fallback page
                // margins; downgrade geometry alone to a warning until the official style file is installed.
                if plc == "geometry" && !uses_official_style {
                    warnings.push(format!(
                        "venue.forbidden-packages: fallback build loads `geometry` (forbidden once official `{}` is installed)",
                        main_style_stem.as_deref().unwrap_or("aaai.sty")
                    ));
                } else if !found_forbidden.contains(pkg) {
                    found_forbidden.push(pkg.clone());
                }
            }
        }
        if !found_forbidden.is_empty() {
            errors.push(format!(
                "venue.forbidden-packages: {venue_label} forbids LaTeX package(s) {:?} (desk-reject rule)",
                found_forbidden
            ));
        }
    }

    // 2. Core publication typography packages
    let has_booktabs = combined.contains("{booktabs}");
    let has_microtype = main_clean.contains("{microtype}");
    let hyperref_forbidden = forbidden_pkg_set.contains("hyperref");
    let has_hyperref = uses_acl_sty || main_clean.contains("{hyperref}");
    if !has_booktabs {
        warnings
            .push("venue.typography: missing \\usepackage{booktabs} for publication tables".into());
    }
    if !has_microtype {
        warnings.push("venue.typography: missing \\usepackage{microtype} for optimal line breaks and zero Overfull hbox".into());
    }
    if !hyperref_forbidden && !has_hyperref {
        warnings.push("venue.typography: missing \\usepackage{hyperref} for clickable citations and cross-references".into());
    }
    if is_acl && !main_clean.contains("{inconsolata}") {
        warnings.push("venue.acl-typography: ACL official template recommends \\usepackage{inconsolata} for crisp monospace fonts".into());
    }
    checks.insert(
        "typography_packages".into(),
        json!({"booktabs": has_booktabs, "microtype": has_microtype, "hyperref": has_hyperref, "hyperref_forbidden": hyperref_forbidden}),
    );

    // 3. Layout tampering / desk-reject hacks
    static RE_TAMPER_BASE: OnceLock<Regex> = OnceLock::new();
    let re_tamper_base = RE_TAMPER_BASE.get_or_init(|| {
        Regex::new(r"\\(?:renewcommand|def)\s*\{?\s*\\baselinestretch\s*\}?|\\linespread\s*\{\s*0\.\d+\s*\}|\\addtolength\s*\{\\(?:textheight|textwidth|columnsep|oddsidemargin|evensidemargin|topmargin)\}")
            .expect("valid static regex: tamper_base")
    });
    static RE_NEG_VSPACE: OnceLock<Regex> = OnceLock::new();
    let re_neg_vspace = RE_NEG_VSPACE.get_or_init(|| {
        Regex::new(r"\\vspace\*?\s*\{\s*-\s*(\d+(?:\.\d+)?)\s*(pt|mm|cm|em|ex|in)\s*\}")
            .expect("valid static regex: neg_vspace")
    });
    if re_tamper_base.is_match(&combined) {
        errors.push(
            "venue.layout-tampering: forbidden layout override (\\baselinestretch / \\linespread / \\addtolength margin hack) risks immediate desk rejection"
                .to_string(),
        );
    }
    if uses_official_style && target_family != "colm" {
        if loaded_pkgs.iter().any(|(p, _)| p == "geometry") {
            errors.push(format!(
                "venue.layout-tampering: loading geometry alongside official `{}.sty` overrides official {venue_label} margins",
                main_style_stem.as_deref().unwrap_or("venue")
            ));
        }
    } else if uses_acl_sty && main_clean.contains("{geometry}") {
        errors.push(
            "venue.layout-tampering: loading geometry alongside official acl.sty overrides official ACL margins"
                .to_string(),
        );
    }
    // Flag negative \vspace outside the standard fallback title block (allow small <= 1.2em inside \title/\twocolumn header).
    let body_after_begin = combined
        .find("\\begin{document}")
        .map(|p| &combined[p..])
        .unwrap_or(&combined);
    for cap in re_neg_vspace.captures_iter(body_after_begin) {
        let amt = cap[1].parse::<f64>().unwrap_or(0.0);
        let unit = &cap[2];
        let pt_equiv = match unit {
            "pt" => amt,
            "mm" => amt * 2.835,
            "cm" => amt * 28.35,
            "in" => amt * 72.0,
            "em" => amt * 10.0,
            "ex" => amt * 4.5,
            _ => amt,
        };
        if pt_equiv >= 4.0 && !cap[0].contains("-1.0em") {
            errors.push(format!(
                "venue.layout-tampering: negative vertical space squeeze ({}) inside body risks ACL/CCF-A desk rejection",
                &cap[0]
            ));
            break;
        }
    }

    // 4. Venue mode options/commands & double-blind anonymity hard gate
    if let Some(mode_rules) = edition
        .as_ref()
        .and_then(|ed| ed.pointer(&format!("/modes/{eff_stage}")))
        .and_then(Value::as_object)
    {
        if let Some((pkg_name, opt_tokens)) = &loaded_official_style {
            if let Some(forbidden_opts) = mode_rules
                .get("forbidden_options")
                .and_then(Value::as_array)
            {
                for fo in forbidden_opts.iter().filter_map(Value::as_str) {
                    if opt_tokens.iter().any(|t| t == fo) {
                        errors.push(format!(
                            "venue.mode: {venue_label} ({eff_stage}) forbids option [{fo}] on \\usepackage{{{pkg_name}}}"
                        ));
                    }
                }
            }
            if let Some(required_opts) =
                mode_rules.get("required_options").and_then(Value::as_array)
            {
                for ro in required_opts.iter().filter_map(Value::as_str) {
                    if !opt_tokens.iter().any(|t| t == ro) {
                        errors.push(format!(
                            "venue.mode: {venue_label} ({eff_stage}) requires option [{ro}] on \\usepackage{{{pkg_name}}}"
                        ));
                    }
                }
            }
        }
        if let Some(forbidden_cmds) = mode_rules
            .get("forbidden_commands")
            .and_then(Value::as_array)
        {
            for fc in forbidden_cmds.iter().filter_map(Value::as_str) {
                if main_clean.contains(fc) {
                    errors.push(format!(
                        "venue.mode: {venue_label} ({eff_stage}) forbids command `{fc}` (would de-anonymize submission)"
                    ));
                }
            }
        }
    } else if is_submission && double_blind && uses_acl_sty {
        if let Some(opts) = acl_package_options(&main_clean) {
            let opt_tokens: Vec<&str> = opts.split(',').map(str::trim).collect();
            if opt_tokens.contains(&"final") || opt_tokens.contains(&"preprint") {
                errors.push(format!(
                    "venue.anonymity: ACL submission forbids [final]/[preprint] option in \\usepackage[{opts}]{{acl}}; use \\usepackage[review]{{acl}}"
                ));
            } else if !opt_tokens.contains(&"review") {
                errors.push(
                    "venue.anonymity: ACL submission requires \\usepackage[review]{acl} for anonymity and line numbers"
                        .to_string(),
                );
            }
        }
    }

    if is_blind_stage && double_blind {
        if forbid_ack {
            static RE_ACK: OnceLock<Regex> = OnceLock::new();
            let re_ack = RE_ACK.get_or_init(|| {
                Regex::new(
                    r"(?i)\\(?:section|subsection|paragraph)\*?\{\s*Acknowledg(?:e)?ments\s*\}",
                )
                .expect("valid static regex: ack_section")
            });
            if re_ack.is_match(&combined) {
                errors.push(
                    "venue.anonymity: Acknowledgments section is forbidden in double-blind submission builds"
                        .to_string(),
                );
            }
        }
        if target_family == "ijcai" {
            static RE_CONTRIB_STMT: OnceLock<Regex> = OnceLock::new();
            let re_contrib = RE_CONTRIB_STMT.get_or_init(|| {
                Regex::new(r"(?i)\\(?:section|subsection)\*?\{\s*Contribution\s+Statement\s*\}")
                    .expect("ijcai contrib stmt regex")
            });
            if re_contrib.is_match(&combined) {
                errors.push(
                    "venue.anonymity: IJCAI forbids Contribution Statement in anonymous submission builds"
                        .to_string(),
                );
            }
        }
        // Detect non-anonymous code repositories (allow anonymous.4open.science and clearly cited
        // third-party benchmark/library repositories referenced in Related Work / Setup).
        static RE_NONANON_REPO: OnceLock<Regex> = OnceLock::new();
        let re_repo = RE_NONANON_REPO.get_or_init(|| {
            Regex::new(r"(?i)https?://(?:www\.)?(?:github\.com|gitlab\.com|huggingface\.co)/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
                .expect("valid static regex: nonanon_repo")
        });
        for m in re_repo.find_iter(&combined) {
            let url = m.as_str();
            let lc_url = url.to_lowercase();
            let line_start = combined[..m.start()].rfind('\n').map_or(0, |i| i + 1);
            let line_end = combined[m.end()..]
                .find('\n')
                .map_or(combined.len(), |i| m.end() + i);
            let surrounding = combined[line_start..line_end].to_lowercase();
            let looks_like_author_release = surrounding.contains("our code")
                || surrounding.contains("our implementation")
                || surrounding.contains("code is available")
                || surrounding.contains("release our")
                || surrounding.contains("project page");
            let looks_like_cited_external = !looks_like_author_release
                && (surrounding.contains("\\cite")
                    || lc_url.contains("huggingface.co/datasets")
                    || lc_url.contains("huggingface.co/qwen")
                    || lc_url.contains("huggingface.co/meta-llama")
                    || lc_url.contains("github.com/swebench")
                    || lc_url.contains("github.com/princeton-nlp")
                    || lc_url.contains("github.com/laude-institute")
                    || lc_url.contains("github.com/vllm-project")
                    || lc_url.contains("github.com/huggingface"));
            if !lc_url.contains("anonymous")
                && !lc_url.contains("acl-org")
                && !looks_like_cited_external
            {
                errors.push(format!(
                    "venue.anonymity: potentially de-anonymizing repository URL {url:?} found in blind submission (use anonymous.4open.science or omit until camera-ready)"
                ));
                break;
            }
        }
        static RE_GRANT: OnceLock<Regex> = OnceLock::new();
        let re_grant = RE_GRANT.get_or_init(|| {
            Regex::new(r"(?i)\b(?:NSF\s+Grant|NSFC\s+(?:Grant|No)|Grant\s+No\.?\s*[A-Z0-9-]+|supported\s+by\s+grant)\b")
                .expect("valid static regex: grant_disclosure")
        });
        if let Some(m) = re_grant.find(&combined) {
            errors.push(format!(
                "venue.anonymity: funding/grant disclosure ({:?}) violates double-blind review",
                m.as_str()
            ));
        }
        if let Some(ptxt) = pdf_text {
            if uses_official_style {
                if let Some(markers) = edition
                    .as_ref()
                    .and_then(|ed| ed.pointer("/anonymity/pdf_markers"))
                    .and_then(Value::as_array)
                {
                    for marker in markers.iter().filter_map(Value::as_str) {
                        if !marker.is_empty() && !ptxt.contains(marker) {
                            errors.push(format!(
                                "venue.anonymity: compiled PDF missing official {venue_label} anonymous header marker {marker:?}"
                            ));
                        }
                    }
                }
            } else if uses_acl_sty && !ptxt.contains("Anonymous ACL submission") {
                errors.push(
                    "venue.anonymity: compiled PDF missing official \"Anonymous ACL submission\" header marker"
                        .to_string(),
                );
            }
        }
    }

    // 5. Mandatory & venue-specific sections (ACL Limitations + all pinned required_sections)
    static RE_LIM_HDR: OnceLock<Regex> = OnceLock::new();
    let re_lim = RE_LIM_HDR.get_or_init(|| {
        Regex::new(r"(?im)\\section(\*?)\{\s*Limitations\s*\}")
            .expect("valid static regex: lim_hdr")
    });
    static RE_CONCL_HDR: OnceLock<Regex> = OnceLock::new();
    let re_concl = RE_CONCL_HDR.get_or_init(|| {
        Regex::new(r"(?im)\\section\*?\{\s*(?:Conclusion|Conclusions|Conclusion\s+and\s+Future\s+Work|Discussion\s+and\s+Conclusion)\s*\}")
            .expect("valid static regex: concl_hdr")
    });
    static RE_BIB_START: OnceLock<Regex> = OnceLock::new();
    let re_bib = RE_BIB_START.get_or_init(|| {
        Regex::new(r"\\bibliography\{|\\printbibliography\b|\\begin\{thebibliography\}")
            .expect("valid static regex: bib_start")
    });
    static RE_ANY_HEADING: OnceLock<Regex> = OnceLock::new();
    let re_any_heading = RE_ANY_HEADING.get_or_init(|| {
        Regex::new(
            r"(?im)\\(?:section|subsection|subsubsection)\*?(?:\[[^\]]*\])?\{\s*([^{}]+?)\s*\}",
        )
        .expect("valid static regex: any_heading")
    });

    let lim_match = re_lim.captures(&combined);
    let has_limitations = lim_match.is_some();
    checks.insert("has_limitations".into(), json!(has_limitations));

    if is_acl {
        match lim_match {
            None => {
                errors.push(
                    "venue.acl-limitations: mandatory dedicated \\section*{Limitations} section is missing (ACL/ARR desk-reject requirement)"
                        .to_string(),
                );
            }
            Some(cap) => {
                if let Some(full) = cap.get(0) {
                    let is_starred = cap.get(1).is_some_and(|m| m.as_str() == "*");
                    if !is_starred {
                        warnings.push(
                            "venue.acl-limitations: use unnumbered \\section*{Limitations} (per official ACL template) instead of numbered \\section{Limitations}"
                                .to_string(),
                        );
                    }
                    if let Some(concl_m) = re_concl.find(&combined) {
                        if full.start() < concl_m.start() {
                            errors.push(
                                "venue.acl-limitations: Limitations section must appear AFTER Conclusion and BEFORE References"
                                    .to_string(),
                            );
                        }
                    }
                    if let Some(bib_m) = re_bib.find(&combined) {
                        if full.start() > bib_m.start() {
                            errors.push(
                                "venue.acl-limitations: Limitations section must appear BEFORE References/Bibliography"
                                    .to_string(),
                            );
                        }
                    }
                    if let Some(body_end_pos) =
                        combined.find(&format!("\\label{{{BODY_END_LABEL}}}"))
                    {
                        if full.start() < body_end_pos {
                            errors.push(format!(
                                "venue.acl-limitations: Limitations section must appear AFTER \\label{{{BODY_END_LABEL}}} (ACL exempts Limitations from the {page_limit}-page limit; placing it inside the counted body pads main pages)"
                            ));
                        }
                    }
                    let lim_end = combined[full.end()..]
                        .find("\\section")
                        .or_else(|| re_bib.find(&combined[full.end()..]).map(|m| m.start()))
                        .map(|rel| full.end() + rel)
                        .unwrap_or(combined.len());
                    let lim_body = &combined[full.end()..lim_end];
                    if lim_body.contains("\\begin{table") || lim_body.contains("\\begin{figure") {
                        errors.push(
                            "venue.acl-limitations: Limitations section must not contain tables or figures (ACL prohibits smuggling extra experimental content into exempt space)"
                                .to_string(),
                        );
                    }
                }
            }
        }
    } else if let Some(cap) = lim_match {
        // Non-ACL venues (NeurIPS, ICML, ICLR, COLM, CVPR, AAAI, IJCAI) do NOT exempt Limitations!
        // Reject placing Limitations after `tofu-pipeline-body-end`, which would undercount body pages.
        if let (Some(full), Some(body_end_pos)) = (
            cap.get(0),
            combined.find(&format!("\\label{{{BODY_END_LABEL}}}")),
        ) {
            if full.start() > body_end_pos {
                errors.push(format!(
                    "venue.body-end-placement: {venue_label} does NOT exempt Limitations from the {page_limit}-page body limit, yet \\section{{Limitations}} appears after \\label{{{BODY_END_LABEL}}}"
                ));
            }
        }
    }

    // 5b. Catalog-driven required sections & TODO markers for exact pinned non-ACL editions
    if exact_pinned_match && !is_acl {
        let all_headings: HashSet<String> = re_any_heading
            .captures_iter(&combined)
            .map(|c| {
                c[1].split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase()
            })
            .collect();
        let reqs = venue_required_sections(edition.as_ref(), venue_label, eff_stage);
        let mut missing_req = Vec::new();
        for (req_heading, todo_markers, note) in &reqs {
            let norm = req_heading
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            if !all_headings.contains(&norm) {
                missing_req.push(req_heading.clone());
                let extra_hint = if norm == "ai disclosure statement"
                    && all_headings.contains("ai use statement")
                {
                    " (found 'AI Use Statement', but official CFP/AI policy mandates exact heading 'AI Disclosure Statement')"
                } else {
                    ""
                };
                let note_suffix = note
                    .as_deref()
                    .map(|n| format!(" [{n}]"))
                    .unwrap_or_default();
                errors.push(format!(
                    "venue.required-section: {venue_label} requires section heading '{req_heading}'{extra_hint}{note_suffix}"
                ));
            }
            for todo in todo_markers {
                if combined.contains(todo.as_str()) {
                    errors.push(format!(
                        "venue.required-section-todo: {venue_label} section '{req_heading}' still contains unfinished placeholder `{todo}`"
                    ));
                }
            }
        }
        checks.insert("required_sections_missing".into(), json!(missing_req));
    }

    // 5c. Inline appendix prohibition for separate-supplementary venues (AAAI / IJCAI / CVPR)
    if exact_pinned_match && is_submission && venue_forbids_inline_appendix(venue_label) {
        if let Some(app_pos) = combined.find("\\appendix") {
            let after_bib = re_bib
                .find(&combined)
                .is_some_and(|bib_m| app_pos > bib_m.start());
            if after_bib || target_family == "cvpr" {
                errors.push(format!(
                    "venue.inline-appendix-forbidden: {venue_label} prohibits appendices after References in the main submission PDF (split supplementary material into `supplementary.tex` via `paper_switch_venue`)"
                ));
            }
        }
    }

    // 6. Ethics & Reproducibility coverage
    static RE_ETHICS: OnceLock<Regex> = OnceLock::new();
    let re_ethics = RE_ETHICS.get_or_init(|| {
        Regex::new(r"(?i)\\section\*?\{\s*(?:Ethics\s+Statement|Ethical\s+Considerations|Ethical\s+Statement|Broader\s+Impact|Ethics)\s*\}")
            .expect("valid static regex: ethics_hdr")
    });
    static RE_REPRO: OnceLock<Regex> = OnceLock::new();
    let re_repro = RE_REPRO.get_or_init(|| {
        Regex::new(r"(?i)\b(?:hyperparameter|learning\s+rate|batch\s+size|random\s+seed|seeds|reproducib|A100|H100|V100|GPU|compute\s+budget)\b")
            .expect("valid static regex: repro_keywords")
    });
    let has_ethics = re_ethics.is_match(&combined);
    let has_repro = re_repro.is_match(&combined);
    checks.insert("has_ethics_statement".into(), json!(has_ethics));
    checks.insert("has_reproducibility_details".into(), json!(has_repro));
    if is_acl && !has_ethics {
        warnings.push(
            "venue.acl-ethics: consider adding an optional unnumbered \\section*{Ethics Statement} (exempt from page limit, expected for ARR Responsible NLP Checklist)"
                .to_string(),
        );
    }
    if !has_repro {
        warnings.push(
            "venue.reproducibility: manuscript lacks explicit reproducibility details (hyperparameters, random seeds, hardware/GPU compute)"
                .to_string(),
        );
    }

    // 7. Float placement hygiene (orphan float / invalid two-column figure*[h] detection)
    static RE_BAD_STAR_FLOAT: OnceLock<Regex> = OnceLock::new();
    let re_bad_star = RE_BAD_STAR_FLOAT.get_or_init(|| {
        Regex::new(r"\\begin\{(figure\*|table\*)\}\[([^\]]*)\]")
            .expect("valid static regex: bad_star_float")
    });
    for cap in re_bad_star.captures_iter(&combined) {
        let env = &cap[1];
        let spec = &cap[2];
        if (spec.contains('h') || spec.contains('H') || spec.contains('b')) && !spec.contains('t') {
            warnings.push(format!(
                "venue.float-placement: \\begin{{{env}}}[{spec}] is invalid in LaTeX twocolumn (forces float to end of paper / orphan float page); use [{env}][t]"
            ));
        }
    }
    if !target_two_col
        && target_family != "generic"
        && (combined.contains("\\begin{figure*}") || combined.contains("\\begin{table*}"))
    {
        warnings.push(format!(
            "venue.float-placement: single-column venue {venue_label} contains starred figure*/table* floats (restricts placement to [tp]); convert to figure/table via `paper_switch_venue`"
        ));
    }
    if combined.contains("\\begin{figure}[H]") || combined.contains("\\begin{table}[H]") {
        warnings.push(
            "venue.float-placement: rigid [H] float specifier causes large mid-page whitespace holes; prefer [t]"
                .to_string(),
        );
    }

    // 8. Page limit, max_total_pages, & compile log hard gates
    let has_body_end_label = main_clean.contains(BODY_END_LABEL);
    checks.insert("has_body_end_label".into(), json!(has_body_end_label));
    if !has_body_end_label {
        warnings.push(format!(
            "venue.page-limit: main.tex lacks \\label{{{BODY_END_LABEL}}} before References/exempt sections; body page count may include references"
        ));
    }
    if let Some(qa) = compile_qa {
        if let Some(bp) = qa.get("body_pages").and_then(Value::as_u64) {
            checks.insert("body_pages".into(), json!(bp));
            checks.insert("page_limit".into(), json!(page_limit));
            if bp > page_limit {
                errors.push(format!(
                    "venue.page-limit: body_pages {bp} exceeds {venue_label} ({eff_paper_type}/{eff_stage}) page limit of {page_limit} ({bp} > {page_limit})"
                ));
            }
        }
        if let Some(max_tot) = max_total_pages {
            let tot = qa.get("total_pages").and_then(Value::as_u64).or_else(|| {
                pdf_text.map(|pt| {
                    let pages: Vec<&str> = pt.split('\x0c').collect();
                    let n = if pages.last().is_some_and(|p| p.trim().is_empty()) {
                        pages.len().saturating_sub(1)
                    } else {
                        pages.len()
                    };
                    n as u64
                })
            });
            if let Some(tp) = tot.filter(|&p| p > 0) {
                checks.insert("total_pages".into(), json!(tp));
                checks.insert("max_total_pages".into(), json!(max_tot));
                if tp > max_tot {
                    errors.push(format!(
                        "venue.max-total-pages: total_pages {tp} exceeds {venue_label} ({eff_stage}) hard total page limit of {max_tot} ({tp} > {max_tot})"
                    ));
                }
            }
        }
        let overfull = qa
            .get("overfull_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let all_overfull = qa
            .get("all_overfull_count")
            .and_then(Value::as_u64)
            .unwrap_or(overfull);
        if overfull > 0 {
            errors.push(format!(
                "venue.overfull-hbox: {overfull} severe Overfull hbox/vbox warning(s) (>1pt) violate zero-overflow publication quality"
            ));
        } else if all_overfull > 0 {
            warnings.push(format!(
                "venue.overfull-hbox: {all_overfull} minor TeX Overfull box(es) (0.1–1.0pt) detected in compile log"
            ));
        }
        if let Some(ftl) = qa.get("float_too_large").and_then(Value::as_array) {
            if !ftl.is_empty() {
                errors.push(format!(
                    "venue.float-overflow: {} float(s) too large for page ({:?})",
                    ftl.len(),
                    ftl.first()
                ));
            }
        }
        if let Some(ur) = qa.get("undefined_references").and_then(Value::as_array) {
            if !ur.is_empty() {
                errors.push(format!("venue.undefined-refs: {ur:?}"));
            }
        }
        if let Some(uc) = qa.get("undefined_citations").and_then(Value::as_array) {
            if !uc.is_empty() {
                errors.push(format!("venue.undefined-cites: {uc:?}"));
            }
        }
    }

    json!({
        "passed": errors.is_empty(),
        "venue": venue_label,
        "venue_family": target_family,
        "edition_id": edition.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
        "stage": eff_stage,
        "paper_type": eff_paper_type,
        "page_limit": page_limit,
        "max_total_pages": max_total_pages,
        "is_acl_family": is_acl,
        "checks": checks,
        "errors": errors,
        "warnings": warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_catalogue_validates() {
        let catalogue = shipped_catalogue();
        let errors = validate_catalogue(&catalogue);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn resolve_pinned_and_refusals() {
        let catalogue = shipped_catalogue();
        let resolved = resolve_edition(
            "icml",
            Some(&json!(2027)),
            None,
            None,
            "submission",
            None,
            &catalogue,
        )
        .unwrap();
        assert_eq!(resolved["submission_ready"], true);
        assert_eq!(resolved["edition"]["id"], "icml-2027");
        assert!(resolved["page_limit"].is_number(), "{resolved}");
        // Unpinned/unverified future years refuse without draft_on.
        let unpinned_err = resolve_edition(
            "neurips",
            Some(&json!(2027)),
            None,
            None,
            "submission",
            None,
            &catalogue,
        )
        .unwrap_err();
        assert_eq!(unpinned_err.error_type, "TemplateRefused");
        assert!(
            unpinned_err.message.contains("2027"),
            "unexpected unpinned error: {}",
            unpinned_err.message
        );
        // Missing year for a per-year venue refuses.
        let missing_year_err =
            resolve_edition("icml", None, None, None, "submission", None, &catalogue).unwrap_err();
        assert_eq!(missing_year_err.error_type, "TemplateRefused");
        assert!(
            missing_year_err.message.to_lowercase().contains("year"),
            "unexpected missing-year error: {}",
            missing_year_err.message
        );
        // Draft-on an earlier pinned edition labels not submission-ready.
        let draft = resolve_edition(
            "neurips",
            Some(&json!(2027)),
            None,
            None,
            "submission",
            Some("neurips-2026"),
            &catalogue,
        )
        .unwrap();
        assert_eq!(draft["submission_ready"], false);
        assert!(
            draft["draft_label"]
                .as_str()
                .unwrap_or("")
                .contains("DRAFT"),
            "{draft}"
        );
    }

    #[test]
    fn frame_main_tex_and_fallback_emit_body_end_label() {
        let kit = json!({
            "stage": "submission",
            "track_option": "main",
            "files": { "neurips_2026.sty": "abc" }
        });
        let tex = frame_main_tex(
            "neurips",
            &kit,
            "Sample Title",
            "Anonymous",
            "Abstract body.",
            "\\section{Introduction}\nHello.",
            "refs",
            "% extra",
        )
        .unwrap();
        assert!(tex.contains("\\usepackage[main]{neurips_2026}"));
        assert!(tex.contains(BODY_END_LABEL));
        assert!(tex.contains("\\bibliography{refs}"));

        let fallback = frame_fallback_ccfa_tex(
            "ICML 2026",
            "Fallback Title",
            "Anonymous",
            "Abstract.",
            "\\section{Intro}\nHi.",
            "\\bibliography{refs}",
            "% extra",
            true,
        );
        assert!(fallback.contains("twocolumn"));
        assert!(fallback.contains("microtype"));
        assert!(fallback.contains(BODY_END_LABEL));
    }

    #[test]
    fn frame_main_tex_emits_float_hygiene_without_touching_geometry() {
        let icml_kit = json!({
            "stage": "submission",
            "files": { "icml2027.sty": "abc" }
        });
        let icml = frame_main_tex(
            "icml",
            &icml_kit,
            "ICML Title",
            "Anonymous",
            "Abstract.",
            "\\section{Intro}\nHi.",
            "refs",
            "",
        )
        .expect("icml kit frames");
        assert!(
            icml.contains("\\renewcommand{\\dbltopfraction}{0.9}"),
            "{icml}"
        );
        assert!(
            icml.contains("\\renewcommand{\\floatpagefraction}{0.85}"),
            "{icml}"
        );
        assert!(!icml.contains("\\geometry"), "{icml}");
        assert!(!icml.contains("\\usepackage{geometry}"), "{icml}");

        let acl_kit = json!({
            "stage": "submission",
            "files": { "acl.sty": "abc", "acl_natbib.bst": "def" }
        });
        let acl = frame_main_tex(
            "acl",
            &acl_kit,
            "ACL Title",
            "Anonymous",
            "Abstract.",
            "\\section{Intro}\nHi.",
            "refs",
            "",
        )
        .expect("acl kit frames");
        assert!(
            acl.contains("\\renewcommand{\\dbltopfraction}{0.9}"),
            "{acl}"
        );
        assert!(
            acl.contains("\\renewcommand{\\floatpagefraction}{0.85}"),
            "{acl}"
        );
        assert!(!acl.contains("\\geometry"), "{acl}");
    }

    #[test]
    fn imported_acl_layout_is_inferred_only_from_the_active_review_preamble() {
        assert!(uses_acl_review_layout(
            r"\usepackage [review, hyperref] {acl}"
        ));
        assert!(!uses_acl_review_layout(
            "% \\usepackage[review]{acl}\n\\usepackage[final]{acl}"
        ));
        assert!(!uses_acl_review_layout(r"\usepackage[preview]{acl}"));
        assert!(!uses_acl_review_layout(
            r"\usepackage[review,preprint]{acl}"
        ));
        assert!(!uses_acl_review_layout(
            r"\begin{document} Example \usepackage[review]{acl}"
        ));
    }

    #[test]
    fn acl_arr_frame_places_body_end_before_exempt_limitations_and_matches_acl_geometry() {
        let kit = json!({
            "stage": "submission",
            "files": { "acl.sty": "abc", "acl_natbib.bst": "def" }
        });
        let body = "\\section{Introduction}\nHello.\n\\section{Conclusion}\nDone.\n\\section*{Limitations}\nScope.\n";
        // ARR family must resolve onto official acl.sty frame instead of refusing.
        let arr_tex = frame_main_tex(
            "arr",
            &kit,
            "ACL ARR Paper",
            "Anonymous ACL submission",
            "Abstract body.",
            body,
            "refs",
            "",
        )
        .expect("arr family must frame with acl.sty");
        assert!(arr_tex.contains("\\usepackage[review]{acl}"), "{arr_tex}");
        assert!(arr_tex.contains("\\usepackage{inconsolata}"), "{arr_tex}");
        let end_idx = arr_tex
            .find(BODY_END_LABEL)
            .expect("body end label present");
        let lim_idx = arr_tex
            .find("\\section*{Limitations}")
            .expect("limitations present");
        assert!(
            end_idx < lim_idx,
            "body-end marker MUST precede exempt Limitations section so Limitations does not count toward ACL 8-page limit"
        );

        // Fallback ACL frame must use A4 11pt two-column layout, left-column abstract, and float hygiene.
        let acl_fb = frame_fallback_ccfa_tex(
            "ACL 2027",
            "ACL Fallback Title",
            "Anonymous ACL submission",
            "ACL abstract.",
            body,
            "\\bibliographystyle{plainnat}\n\\bibliography{refs}",
            "",
            true,
        );
        assert!(
            acl_fb.contains("11pt,twocolumn,a4paper"),
            "ACL fallback must use 11pt A4 two-column: {acl_fb}"
        );
        assert!(
            acl_fb.contains("inconsolata") && acl_fb.contains("microtype"),
            "{acl_fb}"
        );
        assert!(!acl_fb.contains("textwidth=") && !acl_fb.contains("textheight="));
        assert!(
            !acl_fb.contains("flushend"),
            "keep anonymous line numbering intact"
        );
        let short =
            frame_fallback_ccfa_tex("ACL", "Title", "Author", "Abstract", body, "", "", true);
        assert!(short.contains(r"\IfFileExists{flushend.sty}"));
        assert!(
            acl_fb.contains("\\begin{abstract}"),
            "ACL places abstract inside left column, not ICML spanning twocolumn box: {acl_fb}"
        );
        assert!(
            acl_fb.contains("\\floatpagefraction"),
            "must include float fraction hygiene against orphan float pages: {acl_fb}"
        );
        let fb_end = acl_fb.find(BODY_END_LABEL).unwrap();
        let fb_lim = acl_fb.find("\\section*{Limitations}").unwrap();
        assert!(
            fb_end < fb_lim,
            "fallback body-end must precede Limitations"
        );
    }

    #[test]
    fn acl_venue_conformance_gate_catches_desk_reject_violations_and_passes_clean_paper() {
        let catalogue = shipped_catalogue();

        // 1. Clean ACL 2027 long submission passes with zero errors.
        let clean_main = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{times}
\usepackage{latexsym}
\usepackage{microtype}
\usepackage{inconsolata}
\usepackage{booktabs}
\begin{document}
\maketitle
\begin{abstract}We study spectral attention.\end{abstract}
\section{Introduction}Intro text.
\section{Method}Method text with hyperparameters lr=1e-4, batch size 32, 3 random seeds on A100 GPUs.
\section{Experiments}Results in Table~\ref{tab:main}.
\section{Conclusion}Summary.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{Limitations}Our bound assumes approximate low-rank key energy.
\section*{Ethics Statement}No personal or sensitive user data is used.
\bibliography{refs}
\end{document}";
        let clean_qa = json!({
            "clean": true,
            "overfull_count": 0,
            "all_overfull_count": 0,
            "overfull_boxes": [],
            "float_too_large": [],
            "undefined_references": [],
            "undefined_citations": [],
            "bibtex_errors": [],
            "body_pages": 8
        });
        let ok = audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            clean_main,
            &[],
            Some(&clean_qa),
            Some("Anonymous ACL submission\n1 Introduction"),
            &catalogue,
        );
        assert_eq!(ok["passed"], true, "clean ACL paper should pass: {ok}");
        assert_eq!(ok["errors"], json!([]), "{ok}");

        // 2. Violation-laden paper catches every ACL desk-reject trigger:
        //    - [final] option in submission mode
        //    - over 8-page body limit (body_pages = 9)
        //    - missing Limitations (or Limitations with smuggled table / before Conclusion)
        //    - Acknowledgments in blind review
        //    - non-anonymous GitHub URL + layout squeezing \vspace{-8pt} + \baselinestretch
        //    - invalid figure*[h] placement + Overfull hbox
        let bad_main = r"\documentclass[10pt]{article}
\usepackage[final]{acl}
\renewcommand{\baselinestretch}{0.94}
\begin{document}
\section{Introduction}Code at https://github.com/myrealname/acl-secret-repo. \vspace{-8pt}
\begin{figure*}[h]\centering X\caption{Bad float.}\label{fig:bad}\end{figure*}
\section{Limitations}
\begin{table}[t]\begin{tabular}{cc}a&b\end{tabular}\end{table}
\section{Conclusion}Done.
\section*{Acknowledgments}Supported by NSF Grant 12345.
\bibliography{refs}
\end{document}";
        let bad_qa = json!({
            "clean": false,
            "overfull_count": 2,
            "all_overfull_count": 2,
            "overfull_boxes": [{"pt": 8.4, "context": "line 10"}],
            "float_too_large": ["Float too large for page by 14pt"],
            "undefined_references": [],
            "undefined_citations": [],
            "bibtex_errors": [],
            "body_pages": 9
        });
        let bad = audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            bad_main,
            &[],
            Some(&bad_qa),
            Some("Jane Doe, University of X"),
            &catalogue,
        );
        assert_eq!(bad["passed"], false, "{bad}");
        let errs: Vec<String> = bad["errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let joined = errs.join("\n").to_lowercase();
        assert!(
            joined.contains("page limit") || joined.contains("9 > 8"),
            "{errs:?}"
        );
        assert!(
            joined.contains("review") || joined.contains("final"),
            "{errs:?}"
        );
        assert!(joined.contains("acknowledg"), "{errs:?}");
        assert!(
            joined.contains("github.com") || joined.contains("anonym"),
            "{errs:?}"
        );
        assert!(
            joined.contains("baselinestretch") || joined.contains("layout"),
            "{errs:?}"
        );
        assert!(joined.contains("limitations"), "{errs:?}");
        assert!(joined.contains("overfull"), "{errs:?}");
    }

    #[test]
    fn venue_conformance_expands_input_tree_in_document_order() {
        let catalogue = shipped_catalogue();
        let main = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro with \citep{alpha2024}.
\input{sections/06_conclusion}
\input{sections/07_limitations_ethics}
\bibliography{references}
\end{document}";
        let sections = vec![
            (
                "sections/06_conclusion.tex".to_string(),
                "\\section{Conclusion}Done.".to_string(),
            ),
            (
                "sections/07_limitations_ethics.tex".to_string(),
                "\\section*{Limitations}Scope.\n\\section*{Ethics Statement}None.".to_string(),
            ),
        ];
        let ok = audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            main,
            &sections,
            None,
            None,
            &catalogue,
        );
        let ok_errs = ok["errors"].as_array().cloned().unwrap_or_default();
        assert!(
            ok_errs.is_empty(),
            "\\input Limitations placed before bibliography must not be flagged: {ok}"
        );

        // Limitations moved after \bibliography in main.tex must still be caught.
        let misplaced_after_bib = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro.
\input{sections/06_conclusion}
\bibliography{references}
\input{sections/07_limitations_ethics}
\end{document}";
        let bad = audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            misplaced_after_bib,
            &sections,
            None,
            None,
            &catalogue,
        );
        let bad_errs = bad["errors"].to_string();
        assert!(
            bad_errs.contains("Limitations section must appear BEFORE References/Bibliography"),
            "Limitations after bibliography must be flagged: {bad}"
        );

        // Limitations placed before Conclusion via \input must also be flagged.
        let misplaced_before_conclusion = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro.
\input{sections/07_limitations_ethics}
\input{sections/06_conclusion}
\bibliography{references}
\end{document}";
        let early = audit_venue_conformance(
            "ACL 2027",
            "submission",
            Some("long"),
            misplaced_before_conclusion,
            &sections,
            None,
            None,
            &catalogue,
        );
        let early_errs = early["errors"].to_string();
        assert!(
            early_errs.contains("Limitations section must appear AFTER Conclusion"),
            "Limitations before Conclusion must be flagged: {early}"
        );
    }

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "tofu-venue-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn build_test_zip_raw(
        name: &str,
        method: u16,
        crc: u32,
        uncomp_size: u32,
        payload: &[u8],
        comment: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x0021u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(payload);

        let cd_offset = out.len() as u32;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x0021u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(0o644u32 << 16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let cd_size = out.len() as u32 - cd_offset;

        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    #[test]
    fn verify_pinned_archive_rejects_mismatched_sha_before_decompressing() {
        let url = "https://example.org/kit.zip";
        let ed = json!({
            "id": "demo-2027",
            "conference": "Demo 2027",
            "archive": {
                "url": url,
                "sha256": "0".repeat(64),
                "retrieved": "2026-12-01",
                "upstream_commit": "expected-commit-sha"
            },
            "kit_dir": "",
            "files": {
                "acl.sty": sha256_hex(b"% ok style")
            }
        });

        // Bogus deflate payload with wrong SHA and wrong EOCD comment: must fail
        // on SHA/commit mismatch rather than attempting deflate decompression.
        let bogus = build_test_zip_raw(
            "acl.sty",
            8,
            0,
            10,
            &[0xFF, 0xFF, 0xFF, 0xFF],
            b"wrong-commit-sha",
        );
        let err = verify_pinned_archive(&ed, &bogus, url).unwrap_err();
        assert_eq!(err.error_type, "TemplateRefused");
        assert!(
            err.message.contains("official archive changed"),
            "expected SHA refusal before decompressing, got: {}",
            err.message
        );

        // Matching EOCD upstream_commit on a regenerated valid archive still succeeds.
        let body = b"% ok style";
        let regen = build_test_zip_raw(
            "acl.sty",
            0,
            crc32fast::hash(body),
            body.len() as u32,
            body,
            b"expected-commit-sha\n",
        );
        let ok = verify_pinned_archive(&ed, &regen, url).expect("matching commit comment passes");
        assert!(
            ok["note"]
                .as_str()
                .unwrap_or("")
                .contains("expected-commit-sha"),
            "{ok}"
        );

        // Oversized (70 MiB) zero-fill deflate archive with matching upstream_commit
        // must be rejected by bounded decompression rather than inflating past 64 MiB.
        let total = 70 * 1024 * 1024usize;
        let zeros = [0u8; 65_536];
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut hasher = crc32fast::Hasher::new();
        let mut left = total;
        while left > 0 {
            let n = left.min(zeros.len());
            std::io::Write::write_all(&mut enc, &zeros[..n]).unwrap();
            hasher.update(&zeros[..n]);
            left -= n;
        }
        let deflated = enc.finish().unwrap();
        let bomb_crc = hasher.finalize();

        let mismatched_bomb = build_test_zip_raw(
            "acl.sty",
            8,
            bomb_crc,
            total as u32,
            &deflated,
            b"wrong-commit-sha",
        );
        let bomb_sha_err = verify_pinned_archive(&ed, &mismatched_bomb, url).unwrap_err();
        assert!(
            bomb_sha_err.message.contains("official archive changed"),
            "unexpected error: {}",
            bomb_sha_err.message
        );

        let matching_commit_bomb = build_test_zip_raw(
            "acl.sty",
            8,
            bomb_crc,
            total as u32,
            &deflated,
            b"expected-commit-sha",
        );
        let bomb_bound_err = verify_pinned_archive(&ed, &matching_commit_bomb, url).unwrap_err();
        assert!(
            bomb_bound_err.message.contains("exceeds") || bomb_bound_err.message.contains("limit"),
            "expected bounded ZIP rejection, got: {}",
            bomb_bound_err.message
        );
    }

    #[test]
    fn extract_verified_kit_files_rejects_nul_traversal_and_symlinks() {
        let root = TempDirGuard::new("extract");
        let dest = root.0.join("dest");
        let outside = root.0.join("outside");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let payload_b64 = base64::engine::general_purpose::STANDARD.encode(b"payload");

        for bad in [
            "acl\0.sty",
            "/etc/passwd",
            "../escape.sty",
            "sub/../../escape.sty",
            "./acl.sty",
            "sub//acl.sty",
            "sub\\acl.sty",
            "sub/",
            "",
        ] {
            let verified = json!({ "members_b64": { bad: payload_b64 } });
            let err = extract_verified_kit_files(&verified, &dest).unwrap_err();
            assert_eq!(err.error_type, "TemplateRefused", "bad={bad:?}");
            assert!(
                err.message.contains("unsafe kit member path"),
                "bad={bad:?}, msg={}",
                err.message
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked_parent = dest.join("linked_dir");
            symlink(&outside, &linked_parent).unwrap();
            let verified_parent =
                json!({ "members_b64": { "linked_dir/escape.sty": payload_b64 } });
            let err = extract_verified_kit_files(&verified_parent, &dest).unwrap_err();
            assert!(
                err.message.contains("unsafe kit member path"),
                "{}",
                err.message
            );
            assert!(!outside.join("escape.sty").exists());

            let outside_file = outside.join("target.sty");
            std::fs::write(&outside_file, b"original").unwrap();
            symlink(&outside_file, dest.join("linked_file.sty")).unwrap();
            let verified_file = json!({ "members_b64": { "linked_file.sty": payload_b64 } });
            let err = extract_verified_kit_files(&verified_file, &dest).unwrap_err();
            assert!(
                err.message.contains("unsafe kit member path"),
                "{}",
                err.message
            );
            assert_eq!(std::fs::read(&outside_file).unwrap(), b"original");

            symlink(outside.join("dangling_out.sty"), dest.join("dangling.sty")).unwrap();
            let verified_dangling = json!({ "members_b64": { "dangling.sty": payload_b64 } });
            let err = extract_verified_kit_files(&verified_dangling, &dest).unwrap_err();
            assert!(
                err.message.contains("unsafe kit member path"),
                "{}",
                err.message
            );
            assert!(!outside.join("dangling_out.sty").exists());

            let linked_dest = root.0.join("linked_dest");
            symlink(&outside, &linked_dest).unwrap();
            let verified_root = json!({ "members_b64": { "root_escape.sty": payload_b64 } });
            assert!(extract_verified_kit_files(&verified_root, &linked_dest).is_err());
            assert!(!outside.join("root_escape.sty").exists());
        }

        let good = json!({ "members_b64": { "sub/nested/acl.sty": payload_b64 } });
        let written = extract_verified_kit_files(&good, &dest).unwrap();
        assert_eq!(written, vec!["sub/nested/acl.sty"]);
        assert_eq!(
            std::fs::read(dest.join("sub/nested/acl.sty")).unwrap(),
            b"payload"
        );

        // Re-extracting over an existing regular file succeeds.
        let updated_b64 = base64::engine::general_purpose::STANDARD.encode(b"updated");
        let updated = json!({ "members_b64": { "sub/nested/acl.sty": updated_b64 } });
        extract_verified_kit_files(&updated, &dest).unwrap();
        assert_eq!(
            std::fs::read(dest.join("sub/nested/acl.sty")).unwrap(),
            b"updated"
        );
    }

    #[test]
    fn cached_catalogue_and_style_stem_regexes_match_all_six_families() {
        assert_eq!(shipped_catalogue(), shipped_catalogue());
        for (family, style_file, expected_pkg) in [
            (
                "iclr",
                "iclr2026_conference.sty",
                "{iclr2026_conference,times}",
            ),
            ("colm", "colm2026_conference.sty", "{colm2026_conference}"),
            ("neurips", "neurips_2026.sty", "{neurips_2026}"),
            ("icml", "icml2027.sty", "{icml2027}"),
            ("aaai", "aaai2026.sty", "{aaai2026}"),
            ("ijcai", "ijcai26.sty", "{ijcai26}"),
        ] {
            let kit = json!({ "files": { style_file: "hash" } });
            let tex = frame_main_tex(family, &kit, "T", "A", "Abs", "Body", "refs", "").unwrap();
            assert!(tex.contains(expected_pkg), "family={family}, tex={tex}");
        }
        let missing = frame_main_tex(
            "iclr",
            &json!({ "files": {} }),
            "T",
            "A",
            "Abs",
            "Body",
            "refs",
            "",
        )
        .unwrap_err();
        assert!(
            missing.message.contains(r"(iclr\d{4}_conference)\.sty"),
            "{}",
            missing.message
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_regular_atomic_nofollow_refuses_symlink_and_cleans_tmp() {
        use std::os::unix::fs::symlink;

        let root = TempDirGuard::new("atomic-nofollow");
        let outside = root.0.join("outside.sty");
        std::fs::write(&outside, b"original").unwrap();
        let linked = root.0.join("linked.sty");
        symlink(&outside, &linked).unwrap();
        let err = write_regular_atomic_nofollow(&linked, b"new").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&outside).unwrap(), b"original");

        let target = root.0.join("target.sty");
        write_regular_atomic_nofollow(&target, b"first").unwrap();
        write_regular_atomic_nofollow(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");

        let dir_target = root.0.join("dir.sty");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(write_regular_atomic_nofollow(&dir_target, b"new").is_err());

        // A trailing-slash target passes the absent re-check but fails rename.
        let rename_fail =
            std::path::PathBuf::from(format!("{}/rename-fail.sty/", root.0.display()));
        assert!(write_regular_atomic_nofollow(&rename_fail, b"new").is_err());

        let leftovers: Vec<_> = std::fs::read_dir(&root.0)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "stray temp files: {leftovers:?}");
    }

    #[test]
    fn multi_venue_conformance_catches_wrong_template_residue_forbidden_pkgs_and_required_sections()
    {
        let cat = shipped_catalogue();

        // 1. NeurIPS 2026 rejects 2-column acl.sty + missing checklist + \answerTODO + post-body-end Limitations
        let wrong_neurips = r"\documentclass[10pt,twocolumn]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section{Limitations}Counted in NeurIPS, not exempt!
\section*{NeurIPS Paper Checklist}
\item Answer: \answerTODO{}
\bibliography{refs}
\end{document}";
        let res = audit_venue_conformance(
            "NeurIPS 2026",
            "submission",
            Some("regular"),
            wrong_neurips,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(res["passed"], false, "{res}");
        let errs = res["errors"].to_string();
        assert!(errs.contains("venue.wrong-template"), "{errs}");
        assert!(errs.contains("venue.layout"), "{errs}");
        assert!(errs.contains("venue.body-end-placement"), "{errs}");
        assert!(errs.contains("venue.required-section-todo"), "{errs}");

        // 2. ICML 2027 enforces Impact Statement + exact AI Disclosure Statement (naming AI Use Statement discrepancy)
        let icml_missing = r"\documentclass{article}
\usepackage[accepted]{icml2027}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\section*{AI Use Statement}We used grammar checks.
\section*{NeurIPS Paper Checklist}Leftover from rejected NeurIPS draft!
\bibliography{refs}
\end{document}";
        let res_icml = audit_venue_conformance(
            "ICML 2027",
            "submission",
            Some("regular"),
            icml_missing,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(res_icml["passed"], false, "{res_icml}");
        let ie = res_icml["errors"].to_string();
        assert!(ie.contains("venue.mode"), "{ie}");
        assert!(ie.contains("venue.stale-residue"), "{ie}");
        assert!(ie.contains("Impact Statement"), "{ie}");
        assert!(ie.contains("AI Disclosure Statement"), "{ie}");
        assert!(ie.contains("AI Use Statement"), "{ie}");

        // 3. AAAI 2027 catches forbidden packages, inline appendix, and max_total_pages > 9
        let bad_aaai = r"\documentclass[letterpaper]{article}
\usepackage[submission]{aaai2027}
\usepackage{hyperref}
\usepackage{wrapfig}
\usepackage{booktabs}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\appendix
\section{Extra}Not allowed in AAAI main PDF.
\end{document}";
        let aaai_qa = json!({"body_pages": 7, "total_pages": 11, "overfull_count": 0});
        let res_aaai = audit_venue_conformance(
            "AAAI 2027",
            "submission",
            Some("regular"),
            bad_aaai,
            &[],
            Some(&aaai_qa),
            None,
            &cat,
        );
        assert_eq!(res_aaai["passed"], false, "{res_aaai}");
        let ae = res_aaai["errors"].to_string();
        assert!(ae.contains("venue.forbidden-packages"), "{ae}");
        assert!(ae.contains("venue.inline-appendix-forbidden"), "{ae}");
        assert!(ae.contains("venue.max-total-pages"), "{ae}");

        // 4. ICLR 2027 submission forbids \iclrfinalcopy and requires AI use statement
        let bad_iclr = r"\documentclass{article}
\usepackage{iclr2027_conference,times}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\iclrfinalcopy
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}";
        let res_iclr = audit_venue_conformance(
            "ICLR 2027",
            "submission",
            Some("regular"),
            bad_iclr,
            &[],
            None,
            None,
            &cat,
        );
        assert_eq!(res_iclr["passed"], false, "{res_iclr}");
        let lre = res_iclr["errors"].to_string();
        assert!(lre.contains("\\iclrfinalcopy"), "{lre}");
        assert!(lre.contains("AI use statement"), "{lre}");

        // 5. inject_body_end_marker_for_venue keeps Limitations inside body for NeurIPS/ICML
        //    but exempts Limitations for ACL!
        let sample_body = "\\section{Method}M.\n\\section{Conclusion}C.\n\\section{Limitations}L.\n\\section*{Impact Statement}I.\n";
        let icml_marked = inject_body_end_marker_for_venue(sample_body, "ICML 2027", None);
        assert!(
            icml_marked.find("\\section{Limitations}").unwrap()
                < icml_marked.find(BODY_END_LABEL).unwrap(),
            "ICML must count Limitations inside body: {icml_marked}"
        );
        assert!(
            icml_marked.find(BODY_END_LABEL).unwrap()
                < icml_marked.find("\\section*{Impact Statement}").unwrap(),
            "ICML must exempt Impact Statement: {icml_marked}"
        );
        let acl_marked = inject_body_end_marker_for_venue(sample_body, "ACL 2027", None);
        assert!(
            acl_marked.find(BODY_END_LABEL).unwrap()
                < acl_marked.find("\\section{Limitations}").unwrap(),
            "ACL must exempt Limitations: {acl_marked}"
        );
    }
}
