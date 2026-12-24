//! Storage-independent construction of legacy project dispatch documents.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const SEG_FIELDS: &[(&str, &str)] = &[
    ("assignments", "assignments"),
    ("batches", "batches"),
    ("coordinatorSettlements", "settlements"),
    ("requestBudgets", "requests"),
    ("scopeChanges", "scope_changes"),
];

pub fn seg_collection(field: &str) -> Option<&'static str> {
    SEG_FIELDS
        .iter()
        .find(|(f, _)| *f == field)
        .map(|(_, c)| *c)
}

pub fn seg_identity<'a>(field: &str, row: &'a Value) -> &'a str {
    let key_name = match field {
        "coordinatorSettlements" => "sourceAttemptId",
        "scopeChanges" => "changeId",
        _ => "id",
    };
    row.get(key_name).and_then(Value::as_str).unwrap_or("")
}

pub fn seg_recovery_metadata(request: &Value, hash: impl Fn(&str) -> String) -> Value {
    let recip = request
        .get("recipientId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cont = request
        .get("delegation")
        .and_then(|d| d.get("policy"))
        .and_then(|p| p.get("continuation"))
        .is_some_and(|v| {
            !v.is_null() && v != &Value::Bool(false) && v.as_object().is_none_or(|m| !m.is_empty())
        });
    json!({
        "recipientKey": hash(recip),
        "continuation": cont,
    })
}

pub fn seg_build_changes(
    field: &str,
    row: &Value,
    sequence: i64,
    version: i64,
    is_new: bool,
    metadata: &Value,
    hash: impl Fn(&str) -> String,
) -> Vec<Value> {
    let ident = seg_identity(field, row);
    let Some(collection) = seg_collection(field) else {
        return Vec::new();
    };
    let mut val = metadata.as_object().cloned().unwrap_or_default();
    val.insert("sequence".into(), json!(sequence));
    val.insert("record".into(), row.clone());
    let mut result = vec![json!({
        "collection": collection,
        "id": hash(ident),
        "expected_version": version,
        "value": Value::Object(val),
    })];
    if is_new {
        let mut prefixes = vec![format!("{collection}:order:")];
        if field == "assignments" {
            if let Some(del) = row
                .get("request")
                .and_then(|q| q.get("delegation"))
                .and_then(Value::as_object)
            {
                if let Some(aid) = del.get("attemptId").and_then(Value::as_str) {
                    prefixes.push(format!("assignments:source:{}:", hash(aid)));
                }
                if let Some(budget) = del
                    .get("policy")
                    .and_then(|p| p.get("requestBudgetId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    prefixes.push(format!("assignments:budget:{}:", hash(budget)));
                }
            }
        }
        for prefix in prefixes {
            let mut idx = Map::new();
            idx.insert("id".into(), Value::String(ident.to_owned()));
            idx.insert("sequence".into(), json!(sequence));
            if prefix == "assignments:order:" {
                idx.insert(
                    "recovery".into(),
                    seg_recovery_metadata(&row["request"], &hash),
                );
            }
            if field == "coordinatorSettlements"
                && row.get("stopReport").is_some_and(|v| {
                    !v.is_null() && v != &Value::Bool(false) && v != &Value::String(String::new())
                })
                && row
                    .get("reportTurnId")
                    .is_none_or(|v| v.is_null() || v == &Value::String(String::new()))
            {
                idx.insert("stopReport".into(), Value::Bool(true));
            }
            result.push(json!({
                "collection": "indexes",
                "id": format!("{prefix}{sequence:020}"),
                "expected_version": 0,
                "value": Value::Object(idx),
            }));
        }
    }
    result
}

/// Append a grant to the canonical dispatch head and produce its durable
/// documents and order indexes. The caller commits them with the head CAS.
pub fn append_document(
    head: &mut Value,
    field: &str,
    row: &Value,
    hash: impl Fn(&str) -> String,
) -> Option<Vec<Value>> {
    let increment = |number: &Value| number.as_i64()?.checked_add(1);
    let sequence = increment(&head["nextSequence"])?;
    let count = increment(&head["counts"][field])?;
    if seg_collection(field).is_none() || seg_identity(field, row).is_empty() {
        return None;
    }
    head["nextSequence"] = json!(sequence);
    head["counts"][field] = json!(count);
    Some(seg_build_changes(
        field,
        row,
        sequence,
        0,
        true,
        &json!({}),
        hash,
    ))
}

pub fn copy_batch(
    original: &Value,
    state_in: &Value,
    fields: &[String],
    max_changes: usize,
    max_bytes: usize,
    hash: impl Fn(&str) -> String,
) -> Result<Value, &'static str> {
    let mut records: Vec<(String, Value)> = Vec::new();
    for field in fields {
        if let Some(arr) = original.get(field).and_then(Value::as_array) {
            for row in arr {
                records.push((field.clone(), row.clone()));
            }
        }
    }
    // Preserve insertion order for source_cohorts matching Python dict
    let mut source_order: Vec<String> = Vec::new();
    let mut source_counts: HashMap<String, i64> = HashMap::new();
    let assignments = original
        .get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for row in &assignments {
        if let Some(source) = row
            .get("request")
            .and_then(|r| r.get("delegation"))
            .and_then(|d| d.get("attemptId"))
            .and_then(Value::as_str)
        {
            if !source.is_empty() {
                if !source_counts.contains_key(source) {
                    source_order.push(source.to_owned());
                }
                *source_counts.entry(source.to_owned()).or_insert(0) += 1;
            }
        }
    }
    for source in source_order {
        let count = source_counts[&source];
        records.push((
            "source_cohorts".to_owned(),
            json!({"sourceAttemptId": source, "assignmentCount": count}),
        ));
    }

    let mut state = state_in.clone();
    let Some(cursor_i64) = state.get("copiedRows").and_then(Value::as_i64) else {
        return Err("Dispatch import cursor changed");
    };
    if state
        .get("copiedRows")
        .map(Value::is_boolean)
        .unwrap_or(false)
        || cursor_i64 < 0
        || (cursor_i64 as usize) > records.len()
    {
        return Err("Dispatch import cursor changed");
    }
    let mut cursor = cursor_i64 as usize;
    let mut next_seq = state
        .get("nextSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let field_set: HashSet<&str> = fields.iter().map(String::as_str).collect();
    if next_seq < 0 || next_seq == i64::MAX {
        return Err("Dispatch import sequence changed");
    }
    let mut changes: Vec<Value> = Vec::new();
    let mut byte_count = 0usize;

    while cursor < records.len() {
        let (field, row) = &records[cursor];
        let proposed = if field == "source_cohorts" {
            let sid = row
                .get("sourceAttemptId")
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![json!({
                "collection": field,
                "id": hash(sid),
                "expected_version": 0,
                "value": row,
            })]
        } else {
            let mut meta = Map::new();
            if field == "requestBudgets" {
                let bid = row.get("id").and_then(Value::as_str).unwrap_or("");
                let cnt = assignments
                    .iter()
                    .filter(|item| {
                        item.get("request")
                            .and_then(|r| r.get("delegation"))
                            .and_then(|d| d.get("policy"))
                            .and_then(|p| p.get("requestBudgetId"))
                            .and_then(Value::as_str)
                            == Some(bid)
                    })
                    .count();
                meta.insert("assignmentCount".into(), Value::from(cnt));
            }
            seg_build_changes(
                field,
                row,
                next_seq + 1,
                0,
                true,
                &Value::Object(meta),
                &hash,
            )
        };
        let size = serde_json::to_string(&proposed).unwrap_or_default().len();
        if !changes.is_empty()
            && (changes.len() + proposed.len() > max_changes || byte_count + size > max_bytes)
        {
            break;
        }
        changes.extend(proposed);
        byte_count += size;
        next_seq = next_seq
            .checked_add(1)
            .ok_or("Dispatch import sequence overflow")?;
        cursor += 1;
        if field_set.contains(field.as_str()) {
            if let Some(counts) = state.get_mut("counts").and_then(Value::as_object_mut) {
                let prev = counts.get(field).and_then(Value::as_i64).unwrap_or(0);
                counts.insert(field.clone(), json!(prev + 1));
            }
        }
        if field == "requestBudgets" {
            if let Some(id) = row.get("id").cloned() {
                if let Some(sm) = state.as_object_mut() {
                    sm.insert("latestBudgetId".into(), id);
                }
            }
        }
    }
    if let Some(sm) = state.as_object_mut() {
        sm.insert("nextSequence".into(), json!(next_seq));
        sm.insert("copiedRows".into(), json!(cursor));
        if cursor == records.len() {
            sm.insert("phase".into(), Value::String("copied".into()));
        }
    }
    Ok(json!({"state": state, "changes": changes}))
}

use crate::legacy_json::canonical_json_str;
use crate::project_dispatch::{CUTOVER_FORMAT, STORAGE_FORMAT};

pub const CAPABILITY: &str = "projectDispatchLegacyCutover";

pub struct Write {
    pub expected_version: u64,
    pub value: Value,
}

#[derive(Default)]
pub struct Plan {
    pub freeze_or_compact: Option<Write>,
    pub head: Option<Write>,
    pub changes: Vec<Value>,
    pub ready: bool,
}

fn owned_source(original: &Value, binding: &Value) -> Result<(), &'static str> {
    let invalid = "Invalid owned legacy project dispatch snapshot";
    let fields = original.as_object().ok_or(invalid)?;
    if original.get("binding") != Some(binding) || !original["assignments"].is_array() {
        return Err(invalid);
    }
    for (field, value) in fields {
        if field == "binding" {
            continue;
        }
        if seg_collection(field).is_none() {
            return Err(invalid);
        }
        let mut seen = HashSet::new();
        for row in value.as_array().ok_or(invalid)? {
            let id = seg_identity(field, row);
            if id.is_empty() || !seen.insert(id) {
                return Err(invalid);
            }
        }
    }
    Ok(())
}

fn version(row: &Value) -> Result<u64, &'static str> {
    if row.is_null() {
        return Ok(0);
    }
    row["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or("Invalid project dispatch storage revision")
}

/// Plan one bounded transaction. The two authorities read and apply this plan
/// in the same transaction so no legacy evidence is sent through a write client.
pub fn plan(
    owner: u64,
    project: &str,
    head: &Value,
    source: &Value,
    limits: (usize, usize),
    hash: impl Fn(&str) -> String,
) -> Result<Plan, &'static str> {
    let head_version = version(head)?;
    let binding = json!({"owner":owner,"projectPath":project});
    let head_value = &head["value"];
    let old_state = &head_value["state"];
    if head_version > 0
        && (head_value["format"] != STORAGE_FORMAT
            || head_value["owner"] != owner
            || head_value["projectPath"] != project
            || !old_state.is_object())
    {
        return Err("Invalid owned project dispatch cutover head");
    }
    let phase = match old_state.get("format") {
        None => None,
        Some(format) if format == CUTOVER_FORMAT => {
            let phase = old_state["phase"]
                .as_str()
                .filter(|phase| matches!(*phase, "copying" | "copied" | "ready"))
                .ok_or("Invalid project dispatch cutover phase")?;
            Some(phase)
        }
        Some(_) => return Err("Invalid project dispatch cutover format"),
    };
    if phase == Some("ready") || (phase.is_none() && source.is_null()) {
        return Ok(Plan {
            ready: true,
            ..Plan::default()
        });
    }
    let source_version = version(source)?;
    if source_version == 0 {
        return Err("Incomplete project dispatch cutover lost its frozen source");
    }
    let marker = &source["value"];
    if marker["format"] != CUTOVER_FORMAT {
        if phase.is_some() {
            return Err("Incomplete project dispatch cutover source is not frozen");
        }
        owned_source(marker, &binding)?;
        return Ok(Plan {
            freeze_or_compact: Some(Write {
                expected_version: source_version,
                value: json!({
                    "format":CUTOVER_FORMAT,"binding":binding,"sourceVersion":source_version,
                    "digest":hash(&canonical_json_str(marker)),"original":marker,
                }),
            }),
            ..Plan::default()
        });
    }

    let original = marker
        .get("original")
        .ok_or("Missing frozen dispatch source")?;
    let digest = marker["digest"]
        .as_str()
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or("Invalid frozen dispatch source digest")?;
    let increments = if original.is_null() { 2 } else { 1 };
    if marker["binding"] != binding
        || marker["sourceVersion"]
            .as_u64()
            .and_then(|version| version.checked_add(increments))
            != Some(source_version)
        || (!original.is_null() && hash(&canonical_json_str(original)) != digest)
    {
        return Err("Invalid frozen project dispatch receipt");
    }
    if !original.is_null() {
        owned_source(original, &binding)?;
    }
    let mut state = old_state.as_object().cloned().unwrap_or_default();
    let fields = SEG_FIELDS
        .iter()
        .map(|(field, _)| (*field).to_owned())
        .collect::<Vec<_>>();
    if phase.is_none() {
        let counts: Map<_, _> = fields
            .iter()
            .map(|field| (field.clone(), json!(0)))
            .collect();
        state.extend(Map::from_iter([
            ("format".into(), json!(CUTOVER_FORMAT)),
            ("phase".into(), json!("copying")),
            ("legacyDigest".into(), json!(digest)),
            ("nextSequence".into(), json!(0)),
            ("copiedRows".into(), json!(0)),
            ("counts".into(), Value::Object(counts)),
        ]));
    }

    let mut state = Value::Object(state);
    if state["legacyDigest"] != digest
        || !state["copiedRows"].is_u64()
        || state["copiedRows"] != state["nextSequence"]
        || !state["counts"].as_object().is_some_and(|counts| {
            counts.len() == fields.len()
                && fields
                    .iter()
                    .all(|field| counts.get(field).is_some_and(Value::is_u64))
        })
    {
        return Err("Invalid project dispatch cutover progress");
    }
    if phase == Some("copied") {
        let mut compact = None;
        if !original.is_null() {
            for field in &fields {
                let expected = original[field].as_array().map_or(0, Vec::len);
                if state["counts"][field] != json!(expected) {
                    return Err("Incomplete copy of project dispatch snapshot");
                }
            }
            let mut value = marker.clone();
            value["original"] = Value::Null;
            compact = Some(Write {
                expected_version: source_version,
                value,
            });
        }
        state["phase"] = json!("ready");
        return Ok(Plan {
            freeze_or_compact: compact,
            head: Some(Write {
                expected_version: head_version,
                value: state,
            }),
            ready: true,
            ..Plan::default()
        });
    }
    if original.is_null() {
        return Err("Incomplete project dispatch cutover lost its frozen source");
    }
    let mut copy = copy_batch(original, &state, &fields, limits.0, limits.1, hash)?;
    Ok(Plan {
        head: Some(Write {
            expected_version: head_version,
            value: copy["state"].take(),
        }),
        changes: copy["changes"]
            .as_array_mut()
            .map(std::mem::take)
            .ok_or("Invalid project dispatch copy changes")?,
        ..Plan::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{DefaultHasher, Hash, Hasher};

    fn hash(text: &str) -> String {
        let mut state = DefaultHasher::new();
        text.hash(&mut state);
        format!("{:064x}", state.finish())
    }

    #[test]
    fn resumes_a_bounded_copy_without_changing_order_or_the_frozen_source() {
        let binding = json!({"owner":1,"projectPath":"/project"});
        let original = json!({
            "binding":binding,
            "assignments":[{"id":"one"},{"id":"two"},{"id":"three"}],
        });
        let mut source = json!({"version":1,"value":original});
        let mut head = Value::Null;
        let advance =
            |head: &Value, source: &Value| plan(1, "/project", head, source, (2, usize::MAX), hash);
        let frozen = advance(&head, &source).unwrap();
        let write = frozen.freeze_or_compact.unwrap();
        assert_eq!(write.expected_version, 1);
        source = json!({"version":2,"value":write.value});
        let mut tampered = source.clone();
        tampered["value"]["original"]["assignments"][0]["id"] = json!("changed");
        assert_eq!(
            advance(&head, &tampered).err(),
            Some("Invalid frozen project dispatch receipt")
        );

        for (index, id) in ["one", "two", "three"].iter().enumerate() {
            let copied = advance(&head, &source).unwrap();
            let write = copied.head.unwrap();
            assert!(!copied.ready);
            assert!(copied.freeze_or_compact.is_none());
            assert_eq!(copied.changes.len(), 2);
            assert_eq!(copied.changes[0]["value"]["record"]["id"], *id);
            assert_eq!(copied.changes[0]["value"]["sequence"], index + 1);
            assert_eq!(source["value"]["original"], original);
            head = json!({
                "version":write.expected_version+1,
                "value":{"format":STORAGE_FORMAT,"projectPath":"/project","owner":1,"state":write.value},
            });
        }
        assert_eq!(head["value"]["state"]["phase"], "copied");
        let published = advance(&head, &source).unwrap();
        assert!(published.ready);
        assert!(published.changes.is_empty());
        assert_eq!(published.head.unwrap().value["phase"], "ready");
        assert_eq!(
            published.freeze_or_compact.unwrap().value["original"],
            Value::Null
        );
    }
}
