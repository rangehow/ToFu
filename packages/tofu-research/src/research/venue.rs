//! Venue template registry (restored trimmed cut, 2026-12-12): edition
//! catalogue validation, per-year edition resolution with draft-on labeling,
//! and pinned-archive verification. Content-rule/conformance probing from
//! the historical longform module is not restored; the document executor
//! enforces pin + page-limit at intake and verifies the archive digest.
//! Data: `venue_catalog.json` (schema `tofu.venue-templates/1`), recovered
//! from the retired Python registry (`lib/longform/documents/venue_templates.json`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{py_repr_str, py_repr_str_list, sha256_hex};
use crate::zip_util::read_zip_bytes;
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
                "{conf}: the official archive changed since it was pinned on {pin_ret} ({pin_url} is sha256 {digest}, pinned {pin_sha}). Re-verify venue freshness for {eid} and update the venue pin before building."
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
    serde_json::from_str(include_str!("venue_catalog.json")).expect("venue catalog parses")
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
    for (rel, val) in members {
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains("..")
            || rel.contains('\\')
            || re_drive_prefix().is_match(rel)
        {
            return Err(ResearchError::template_refused(format!(
                "unsafe kit member path {}",
                py_repr_str(rel)
            )));
        }
        let Some(encoded) = val.as_str() else {
            continue;
        };
        let bytes = b64.decode(encoded).map_err(|e| {
            ResearchError::template_refused(format!("invalid base64 for kit member {rel}: {e}"))
        })?;
        let target = dest_dir.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ResearchError::template_refused(format!("cannot create kit dir: {e}"))
            })?;
        }
        std::fs::write(&target, bytes).map_err(|e| {
            ResearchError::template_refused(format!("cannot write kit member {rel}: {e}"))
        })?;
        written.push(rel.clone());
    }
    written.sort();
    Ok(written)
}

fn find_style_stem(kit: &Value, pattern: &str) -> ResearchResult<String> {
    let re = Regex::new(pattern).expect("valid style stem regex");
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
        "style file matching {pattern} not found in venue kit"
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

/// True when the venue conventionally uses two-column layout (ICML, ACL, EMNLP, CVPR, ICCV, AAAI, IJCAI, KDD, SOSP, OSDI).
pub fn venue_is_two_column(venue_label: &str) -> bool {
    let lc = venue_label.to_lowercase();
    !(lc.contains("neurips") || lc.contains("iclr") || lc.contains("colm"))
}

/// True when the venue conventionally uses author-year citations (ACL, EMNLP, NAACL, ICLR, ICML, AAAI, IJCAI).
pub fn venue_uses_author_year(venue_label: &str) -> bool {
    let lc = venue_label.to_lowercase();
    lc.contains("acl")
        || lc.contains("emnlp")
        || lc.contains("naacl")
        || lc.contains("iclr")
        || lc.contains("icml")
        || lc.contains("aaai")
        || lc.contains("ijcai")
        || lc.contains("colm")
}

fn plain_conference_body(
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
    format!(
        "\\title{{{title}}}\n\
         \\author{{{authors}}}\n\
         \\date{{}}\n\
         \\begin{{document}}\n\
         \\maketitle\n\
         \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
         {body}\n\n\
         \\FloatBarrier\n\
         \\label{{{BODY_END_LABEL}}}\n\
         {style_line}\\bibliography{{{bibfile}}}\n\
         \\end{{document}}\n"
    )
}

/// Assemble a complete `main.tex` framed for an official CCF-A venue kit
/// (`acl`, `iclr`, `colm`, `neurips`, `icml`, `aaai`, `cvpr`, `ijcai`),
/// injecting `extra_preamble` (e.g. `figures::figure_preamble_packages`) and
/// placing `\label{tofu-pipeline-body-end}` immediately before References.
#[allow(clippy::too_many_arguments)]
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
    let is_final = kit.get("stage").and_then(Value::as_str) == Some("camera_ready");
    let extra = if extra_preamble.trim().is_empty() {
        String::new()
    } else {
        format!("{extra_preamble}\n")
    };
    match family.trim().to_lowercase().as_str() {
        "acl" | "emnlp" | "naacl" => {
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
                 {COMMON_CCFA_PKGS}{extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(title, authors, abstract_, body, "", bibfile)
            ))
        }
        "iclr" => {
            let style = find_style_stem(kit, r"(iclr\d{4}_conference)\.sty")?;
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
                 {COMMON_CCFA_PKGS}{extra}\
                 \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
                 \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue]{{hyperref}}\n\
                 \\usepackage{{url}}\n\
                 {fin}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(title, authors, abstract_, body, &style, bibfile)
            ))
        }
        "colm" => {
            let style = find_style_stem(kit, r"(colm\d{4}_conference)\.sty")?;
            let opt = if is_final { "final" } else { "submission" };
            let pre = format!(
                "\\documentclass{{article}}\n\
                 \\usepackage[{opt}]{{{style}}}\n\
                 \\usepackage{{microtype}}\n\
                 \\usepackage{{hyperref}}\n\
                 \\usepackage{{url}}\n\
                 \\usepackage{{lineno}}\n\
                 {COMMON_CCFA_PKGS}{extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(title, authors, abstract_, body, &style, bibfile)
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
                "\\documentclass{{article}}\n\
                 \\usepackage[{opts}]{{{style}}}\n\
                 \\usepackage[utf8]{{inputenc}}\n\
                 \\usepackage[T1]{{fontenc}}\n\
                 \\usepackage{{microtype}}\n\
                 {COMMON_CCFA_PKGS}{extra}\
                 \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
                 \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue]{{hyperref}}\n\
                 \\usepackage{{url}}\n"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(title, authors, abstract_, body, "plainnat", bibfile)
            ))
        }
        "icml" => {
            let style = find_style_stem(kit, r"(icml\d{4})\.sty")?;
            let opt = if is_final { "[accepted]" } else { "" };
            Ok(format!(
                "\\documentclass{{article}}\n\
                 \\usepackage{{microtype}}\n\
                 \\usepackage{{hyperref}}\n\
                 \\usepackage{opt}{{{style}}}\n\
                 {COMMON_CCFA_PKGS}{extra}\
                 \\icmltitlerunning{{{title}}}\n\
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
                 {body}\n\n\
                 \\FloatBarrier\n\
                 \\label{{{BODY_END_LABEL}}}\n\
                 \\bibliography{{{bibfile}}}\n\
                 \\bibliographystyle{{{style}}}\n\
                 \\end{{document}}\n"
            ))
        }
        "aaai" => {
            let style = find_style_stem(kit, r"(aaai\d{4})\.sty")?;
            let opt = if is_final { "" } else { "[submission]" };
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
                 {COMMON_CCFA_PKGS}{extra}\
                 \\title{{{title}}}\n\
                 \\author{{{authors}}}\n\
                 \\affiliations{{}}\n\
                 \\begin{{document}}\n\
                 \\maketitle\n\
                 \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
                 {body}\n\n\
                 \\FloatBarrier\n\
                 \\label{{{BODY_END_LABEL}}}\n\
                 \\bibliography{{{bibfile}}}\n\
                 \\end{{document}}\n"
            ))
        }
        "cvpr" => {
            let year = match kit.get("year") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => "2026".to_string(),
            };
            let opt = if is_final { "" } else { "[review]" };
            let preamble_input = if kit
                .get("files")
                .and_then(Value::as_object)
                .is_some_and(|f| f.contains_key("preamble.tex"))
            {
                "\\input{preamble}\n"
            } else {
                ""
            };
            Ok(format!(
                "\\documentclass[10pt,twocolumn,letterpaper]{{article}}\n\
                 \\usepackage{opt}{{cvpr}}\n\
                 {preamble_input}\
                 {COMMON_CCFA_PKGS}{extra}\
                 \\definecolor{{cvprblue}}{{rgb}}{{0.21,0.49,0.74}}\n\
                 \\usepackage[pagebackref,breaklinks,colorlinks,allcolors=cvprblue]{{hyperref}}\n\
                 \\def\\confName{{CVPR}}\n\
                 \\def\\confYear{{{year}}}\n\
                 \\title{{{title}}}\n\
                 \\author{{{authors}}}\n\
                 \\begin{{document}}\n\
                 \\maketitle\n\
                 \\begin{{abstract}}\n{abstract_}\n\\end{{abstract}}\n\n\
                 {body}\n\n\
                 \\FloatBarrier\n\
                 \\label{{{BODY_END_LABEL}}}\n\
                 {{\\small\n\\bibliographystyle{{ieeenat_fullname}}\n\\bibliography{{{bibfile}}}\n}}\n\
                 \\end{{document}}\n"
            ))
        }
        "ijcai" => {
            let style = find_style_stem(kit, r"(ijcai\d{2,4})\.sty")?;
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
                 {COMMON_CCFA_PKGS}{extra}"
            );
            Ok(format!(
                "{pre}{}",
                plain_conference_body(title, authors, abstract_, body, "named", bibfile)
            ))
        }
        _ => Err(ResearchError::template_refused(format!(
            "no fresh-paper frame for the {family} kit"
        ))),
    }
}

/// Publication-grade CCF-A conference fallback frame (used when no external
/// official `.sty` archive is attached or in offline verification).
/// Produces clean ICML/CVPR-inspired typography: Times/Palatino metrics,
/// microtype protrusion, crisp margins, colored academic hyperlinks, theorem
/// environments, `booktabs`, `pgfplots`/`tikz` palette preamble, and
/// `natbib`-compatible citations.
#[allow(clippy::too_many_arguments)]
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
    let col_opt = if two_column {
        "10pt,twocolumn,letterpaper"
    } else {
        "10pt,letterpaper"
    };
    let geom = if two_column {
        "top=0.88in,bottom=0.92in,left=0.72in,right=0.72in,columnsep=0.26in"
    } else {
        "top=0.95in,bottom=0.95in,left=1.05in,right=1.05in"
    };
    let header_tag = if venue_label.trim().is_empty() {
        "Conference Preprint".to_string()
    } else {
        venue_label.trim().replace(['{', '}', '\\', '%', '_'], " ")
    };
    let extra = if extra_preamble.trim().is_empty() {
        String::new()
    } else {
        format!("{extra_preamble}\n")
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

    let bib_supports_authoryear = bib_block.contains("plainnat")
        || bib_block.contains("abbrvnat")
        || bib_block.contains("unsrtnat")
        || bib_block.contains("acl_natbib")
        || bib_block.contains("icml")
        || bib_block.contains("iclr")
        || bib_block.contains("\\bibitem[");
    let natbib_opt = if venue_uses_author_year(venue_label) && bib_supports_authoryear {
        "authoryear,round"
    } else {
        "numbers,sort&compress"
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
         {extra}\
         \\definecolor{{tofuLinkBlue}}{{HTML}}{{0071BC}}\n\
         \\usepackage[colorlinks=true,citecolor=tofuLinkBlue,linkcolor=tofuLinkBlue,urlcolor=tofuLinkBlue]{{hyperref}}\n\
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
         {body}\n\n\
         \\FloatBarrier\n\
         \\label{{{BODY_END_LABEL}}}\n\
         {bib_block}\n\
         \\end{{document}}\n"
    )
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
}
