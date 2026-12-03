//! Model release watch: candidate projection, v1->v2 state migration, standing/new diffing, review validation.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const STATE_VERSION: i64 = 2;
pub const DECISIONS: &[&str] = &["deferred", "declined"];
pub const MAX_REASON_CHARS: usize = 500;
pub const MAX_SOURCE_URLS: usize = 8;

fn rw_err(msg: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("ReleaseWatchError", msg)
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn build_lead(supply: &Map<String, Value>, listed_at: &Map<String, Value>) -> Value {
    let mut lead = Map::new();
    lead.insert(
        "template".to_owned(),
        supply.get("template").cloned().unwrap_or(Value::Null),
    );
    lead.insert(
        "wire_model_ids".to_owned(),
        supply
            .get("wire_model_ids")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    for field in ["context_window", "capabilities", "actual_pricing"] {
        if let Some(val) = supply.get(field) {
            if is_truthy(Some(val)) {
                lead.insert(field.to_owned(), val.clone());
            }
        }
    }
    if let Some(wires) = supply.get("wire_model_ids").and_then(Value::as_array) {
        if !wires.is_empty() {
            let mut times: Vec<(&Value, f64)> = Vec::with_capacity(wires.len());
            let mut all_ok = true;
            for wire in wires {
                let Some(wire_str) = wire.as_str() else {
                    all_ok = false;
                    break;
                };
                match listed_at.get(wire_str) {
                    Some(v) if is_truthy(Some(v)) => {
                        if let Some(num) = v.as_f64() {
                            times.push((v, num));
                        } else {
                            all_ok = false;
                            break;
                        }
                    }
                    _ => {
                        all_ok = false;
                        break;
                    }
                }
            }
            if all_ok && !times.is_empty() {
                if let Some((best_val, _)) = times.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
                    lead.insert("listed_at".to_owned(), best_val.clone());
                }
            }
        }
    }
    Value::Object(lead)
}

pub fn release_candidates(templates: &[Value], withheld: &[Value]) -> Value {
    let mut feeds = Map::new();
    for row in templates {
        if let Some(obj) = row.as_object() {
            if is_truthy(obj.get("catalog_feed")) {
                if let (Some(key), Some(feed)) = (
                    obj.get("key").and_then(Value::as_str),
                    obj.get("catalog_feed"),
                ) {
                    feeds.insert(key.to_owned(), feed.clone());
                }
            }
        }
    }

    let empty_map = Map::new();
    let mut candidates: Vec<(String, Value)> = Vec::new();
    for row in withheld {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let Some(supply_arr) = obj.get("supply").and_then(Value::as_array) else {
            continue;
        };
        let mut sources: HashSet<&str> = HashSet::new();
        for s in supply_arr {
            if let Some(t) = s.get("template").and_then(Value::as_str) {
                sources.insert(t);
            }
        }
        if sources.is_empty() || !sources.iter().all(|&s| feeds.contains_key(s)) {
            continue;
        }
        let creator_id = obj
            .get("creator_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let model_id = obj
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id = format!("{creator_id}/{model_id}");
        let mut leads = Vec::with_capacity(supply_arr.len());
        for s in supply_arr {
            if let Some(s_obj) = s.as_object() {
                let tmpl = s_obj
                    .get("template")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let listed_at = feeds
                    .get(tmpl)
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("listed_at"))
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map);
                leads.push(build_lead(s_obj, listed_at));
            }
        }
        let candidate = json!({
            "id": id,
            "creator_id": creator_id,
            "model_id": model_id,
            "missing": obj.get("missing").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
            "leads": leads,
        });
        candidates.push((id, candidate));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    let sorted_candidates: Vec<Value> = candidates.into_iter().map(|(_, v)| v).collect();

    json!({
        "feeds": Value::Object(feeds),
        "candidates": sorted_candidates,
    })
}

pub fn observed_at(stamp: Option<&Value>) -> f64 {
    let Some(s) = stamp.and_then(Value::as_str) else {
        return 0.0;
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9;
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9;
        }
    }
    let naive = [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|fmt| NaiveDateTime::parse_from_str(s, fmt).ok())
    .or_else(|| {
        NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(0, 0, 0))
    });
    if let Some(ndt) = naive {
        let local_dt = Local
            .from_local_datetime(&ndt)
            .earliest()
            .or_else(|| Local.from_local_datetime(&ndt).latest());
        if let Some(dt) = local_dt {
            return dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9;
        }
    }
    0.0
}

fn first_observed(feed: &Value) -> CoreUtilsResult<String> {
    let fetched_at = feed
        .get("fetched_at")
        .and_then(Value::as_f64)
        .ok_or_else(|| rw_err("feed is missing numeric fetched_at"))?;
    let secs = fetched_at.floor() as i64;
    let dt = DateTime::<Utc>::from_timestamp(secs, 0)
        .ok_or_else(|| rw_err("feed fetched_at timestamp out of range"))?;
    Ok(dt
        .with_timezone(&Local)
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string())
}

pub fn validated_state(state: &Value) -> CoreUtilsResult<Map<String, Value>> {
    let mut working = match state.as_object() {
        Some(obj) => obj.clone(),
        None => {
            return Err(rw_err(
                "release watch state is unreadable; inspect it instead of re-baselining",
            ))
        }
    };

    let is_v1 = working.get("version").and_then(Value::as_i64) == Some(1);
    if is_v1 {
        if let Some(src_arr) = working.get("sources").and_then(Value::as_array) {
            if src_arr.iter().all(Value::is_string) {
                let mut keys: Vec<String> = src_arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                keys.sort();
                let init_at = working
                    .get("initialized_at")
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut new_sources = Map::new();
                for k in keys {
                    new_sources.insert(k, init_at.clone());
                }
                working.insert("version".to_owned(), json!(STATE_VERSION));
                working.insert("sources".to_owned(), Value::Object(new_sources));
            }
        }
    }

    let valid_version = working.get("version").and_then(Value::as_i64) == Some(STATE_VERSION);
    let valid_sources = working
        .get("sources")
        .and_then(Value::as_object)
        .is_some_and(|srcs| srcs.values().all(|stamp| observed_at(Some(stamp)) > 0.0));
    let valid_baseline = working.get("baseline").is_some_and(Value::is_array);
    let valid_reviews = working.get("reviews").is_some_and(Value::is_object);

    if !(valid_version && valid_sources && valid_baseline && valid_reviews) {
        return Err(rw_err(
            "release watch state is unreadable; inspect it instead of re-baselining",
        ));
    }
    Ok(working)
}

fn is_standing(candidate: &Value, sources: &Map<String, Value>, fresh: &HashSet<String>) -> bool {
    let leads = candidate
        .get("leads")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    leads.iter().all(|lead| {
        let tmpl = lead
            .get("template")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if fresh.contains(tmpl) {
            return true;
        }
        let listed_at = lead.get("listed_at").and_then(Value::as_f64).unwrap_or(0.0);
        let obs = observed_at(sources.get(tmpl));
        listed_at > 0.0 && listed_at < obs
    })
}

pub fn settle_state(
    state: &Value,
    feeds: &Value,
    candidates: &[Value],
    stamp: &str,
) -> CoreUtilsResult<Value> {
    let feeds_obj = feeds
        .as_object()
        .ok_or_else(|| rw_err("feeds must be an object"))?;
    let sorted_feed_keys: Vec<String> = {
        let mut ks: Vec<String> = feeds_obj.keys().cloned().collect();
        ks.sort();
        ks
    };

    let (status, next_state, effective_state): (&str, Value, Map<String, Value>) = if state
        .is_null()
    {
        let mut sources = Map::new();
        for key in &sorted_feed_keys {
            sources.insert(key.clone(), Value::String(first_observed(&feeds_obj[key])?));
        }
        let baseline: Vec<Value> = candidates
            .iter()
            .filter_map(|c| c.get("id").cloned())
            .collect();
        let mut init = Map::new();
        init.insert("version".to_owned(), json!(STATE_VERSION));
        init.insert("initialized_at".to_owned(), Value::String(stamp.to_owned()));
        init.insert("sources".to_owned(), Value::Object(sources));
        init.insert("baseline".to_owned(), Value::Array(baseline));
        init.insert("reviews".to_owned(), Value::Object(Map::new()));
        ("initialized", Value::Object(init.clone()), init)
    } else {
        let current = state
            .as_object()
            .and_then(|o| o.get("version"))
            .and_then(Value::as_i64)
            == Some(STATE_VERSION);
        let mut validated = validated_state(state)?;
        let existing_sources = validated
            .get("sources")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let fresh: HashSet<String> = feeds_obj
            .keys()
            .filter(|k| !existing_sources.contains_key(*k))
            .cloned()
            .collect();

        let mut merged_sources: BTreeMap<String, Value> = existing_sources.into_iter().collect();
        for key in &fresh {
            merged_sources.insert(key.clone(), Value::String(first_observed(&feeds_obj[key])?));
        }
        let sorted_sources: Map<String, Value> = merged_sources.into_iter().collect();
        validated.insert("sources".to_owned(), Value::Object(sorted_sources.clone()));

        let mut known: HashSet<String> = HashSet::new();
        if let Some(bl) = validated.get("baseline").and_then(Value::as_array) {
            for item in bl {
                if let Some(s) = item.as_str() {
                    known.insert(s.to_owned());
                }
            }
        }
        if let Some(revs) = validated.get("reviews").and_then(Value::as_object) {
            for k in revs.keys() {
                known.insert(k.clone());
            }
        }

        let mut standing: Vec<Value> = Vec::new();
        for candidate in candidates {
            if let Some(cid) = candidate.get("id").and_then(Value::as_str) {
                if !known.contains(cid) && is_standing(candidate, &sorted_sources, &fresh) {
                    standing.push(Value::String(cid.to_owned()));
                }
            }
        }

        if current && fresh.is_empty() && standing.is_empty() {
            ("ok", Value::Null, validated)
        } else {
            if let Some(bl) = validated.get_mut("baseline").and_then(Value::as_array_mut) {
                bl.extend(standing);
            }
            ("ok", Value::Object(validated.clone()), validated)
        }
    };

    let baseline_set: HashSet<&str> = effective_state
        .get("baseline")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let empty_reviews = Map::new();
    let reviews = effective_state
        .get("reviews")
        .and_then(Value::as_object)
        .unwrap_or(&empty_reviews);

    let mut report_feeds = Map::new();
    for key in &sorted_feed_keys {
        let feed = &feeds_obj[key];
        report_feeds.insert(
            key.clone(),
            json!({
                "url": feed.get("url").and_then(Value::as_str).unwrap_or(""),
                "fetched_at": feed.get("fetched_at").cloned().unwrap_or(Value::Null),
                "stale": is_truthy(feed.get("stale")),
            }),
        );
    }

    let mut new_candidates = Vec::new();
    let mut deferred_candidates = Vec::new();
    for candidate in candidates {
        let Some(cid) = candidate.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !baseline_set.contains(cid) && !reviews.contains_key(cid) {
            new_candidates.push(candidate.clone());
        }
        if let Some(rev) = reviews.get(cid) {
            if rev.get("decision").and_then(Value::as_str) == Some("deferred") {
                if let Some(mut c_obj) = candidate.as_object().cloned() {
                    c_obj.insert("review".to_owned(), rev.clone());
                    deferred_candidates.push(Value::Object(c_obj));
                }
            }
        }
    }

    let report = json!({
        "status": status,
        "feeds": Value::Object(report_feeds),
        "new": new_candidates,
        "deferred": deferred_candidates,
        "baseline": baseline_set.len(),
    });

    Ok(json!({
        "next_state": next_state,
        "report": report,
    }))
}

pub fn is_valid_https_url(value: &Value) -> bool {
    let Some(raw) = value.as_str() else {
        return false;
    };
    if raw.chars().count() > 2048 {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().is_some_and(|h| !h.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub fn prepare_review(
    identity: &str,
    decision: &str,
    reason: &str,
    source_urls: &[Value],
    candidates: &[Value],
    today: &str,
) -> CoreUtilsResult<Value> {
    if !DECISIONS.contains(&decision) {
        return Err(rw_err(format!(
            "decision must be one of {}",
            DECISIONS.join(", ")
        )));
    }
    let trimmed = reason.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_REASON_CHARS {
        return Err(rw_err(format!(
            "a review needs a reason of at most {MAX_REASON_CHARS} characters"
        )));
    }
    let mut urls: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in source_urls {
        let dedup_key = serde_json::to_string(raw).unwrap_or_default();
        if seen.insert(dedup_key) {
            urls.push(raw.clone());
        }
    }
    if urls.len() > MAX_SOURCE_URLS || !urls.iter().all(is_valid_https_url) {
        return Err(rw_err(format!(
            "sources must be at most {MAX_SOURCE_URLS} HTTPS URLs without credentials"
        )));
    }
    let is_current = candidates
        .iter()
        .any(|c| c.get("id").and_then(Value::as_str) == Some(identity));
    if !is_current {
        return Err(rw_err(format!(
            "{identity} is not a current release candidate"
        )));
    }
    Ok(json!({
        "decision": decision,
        "reason": trimmed,
        "checked_at": today,
        "source_urls": urls,
    }))
}

pub fn apply_review(state: &Value, identity: &str, review: &Value) -> CoreUtilsResult<Value> {
    if state.is_null() {
        return Err(rw_err(
            "release watch is not initialized; run the report first",
        ));
    }
    let mut validated = validated_state(state)?;
    if let Some(reviews) = validated.get_mut("reviews").and_then(Value::as_object_mut) {
        reviews.insert(identity.to_owned(), review.clone());
    }
    Ok(Value::Object(validated))
}

pub fn baseline_identities(state: &Value) -> CoreUtilsResult<Vec<String>> {
    if state.is_null() {
        return Ok(Vec::new());
    }
    let validated = validated_state(state)?;
    let mut items: Vec<String> = validated
        .get("baseline")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    items.sort();
    Ok(items)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn v1_state_upgrades_and_invalid_fails_closed() {
        let v1 = json!({
            "version": 1,
            "initialized_at": "2026-10-29T16:15:29",
            "sources": ["openrouter"],
            "baseline": ["google/gemini-9-test"],
            "reviews": {}
        });
        let upgraded = validated_state(&v1).expect("v1 upgrades");
        assert_eq!(upgraded["version"], 2);
        assert_eq!(upgraded["sources"]["openrouter"], "2026-10-29T16:15:29");

        let bad = json!({
            "version": 2,
            "initialized_at": "2026-10-29T16:15:29",
            "sources": {"openrouter": "yesterday"},
            "baseline": [],
            "reviews": {}
        });
        let err = validated_state(&bad).expect_err("bad stamp rejected");
        assert_eq!(err.error_type, "ReleaseWatchError");
    }

    #[test]
    fn https_and_review_validation() {
        assert!(is_valid_https_url(&json!("https://ai.google.dev/docs")));
        assert!(!is_valid_https_url(&json!("http://example.com/x")));
        assert!(!is_valid_https_url(&json!(
            "https://user:pass@example.com/x"
        )));

        let cands = vec![json!({"id": "google/gemini-9-test"})];
        let rev = prepare_review(
            "google/gemini-9-test",
            "deferred",
            " no public page yet ",
            &[json!("https://ai.google.dev/docs")],
            &cands,
            "2026-11-01",
        )
        .expect("valid review");
        assert_eq!(rev["reason"], "no public page yet");

        let err = prepare_review(
            "google/unlisted",
            "deferred",
            "nope",
            &[],
            &cands,
            "2026-11-01",
        )
        .expect_err("unlisted rejected");
        assert_eq!(err.error_type, "ReleaseWatchError");
    }
}
