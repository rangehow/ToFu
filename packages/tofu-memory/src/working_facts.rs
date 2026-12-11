//! Pure-domain working-facts kernels: canonical SHA-256 digest, acyclicity,
//! freshness status projection, dependency assessment, seal pruning, and consumer
//! revision-range state machine.
//!
//! Pure-Rust owner replacing pure logic in `packages/tofu-memory/src/working_facts/`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::frontmatter::py_json_dumps;

pub mod commands;
pub mod sources;

fn schema() -> &'static Value {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/working_facts_v1.schema.json"
        )))
        .expect("working facts contract")
    })
}

pub fn max_facts() -> usize {
    schema()["x-limits"]["maxFacts"]
        .as_u64()
        .expect("working-facts population bound") as usize
}

/// Model-facing arguments derive from the same proposal accepted by HTTP.
pub fn record_tool_schema() -> Value {
    let mut record = schema()["$defs"]["WorkingFactRecord"].clone();
    record["properties"]
        .as_object_mut()
        .expect("proposal properties")
        .remove("action");
    record["required"]
        .as_array_mut()
        .expect("required proposal properties")
        .retain(|field| field != "action");
    record["properties"]["sources"]["items"] = schema()["$defs"]["WorkingFactSource"].clone();
    record
}

pub fn tool_source_page_size() -> usize {
    schema()["x-limits"]["toolSourcePageSize"]
        .as_u64()
        .expect("working tool-source page size") as usize
}

pub fn canonical_digest(value: &Value) -> String {
    let compact = py_json_dumps(value, true, true);
    let digest = Sha256::digest(compact.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub fn record_payload(owner: &Value, tenant: &Value, conversation_id: &str) -> Value {
    let key = canonical_digest(&json!([owner, tenant, conversation_id]));
    json!({
        "namespace": "working_facts_v1",
        "key": key,
        "user_id": owner,
    })
}

pub fn assert_acyclic(facts: &Map<String, Value>) -> Result<(), String> {
    validate_links(facts, true)
}

fn validate_links(facts: &Map<String, Value>, require_present: bool) -> Result<(), String> {
    let mut visited = HashSet::new();
    let mut visiting = HashSet::new();

    fn visit<'a>(
        id: &'a str,
        facts: &'a Map<String, Value>,
        require_present: bool,
        visited: &mut HashSet<&'a str>,
        visiting: &mut HashSet<&'a str>,
    ) -> Result<(), String> {
        if visiting.contains(id) {
            return Err("Working fact dependencies must be acyclic".into());
        }
        if visited.contains(id) {
            return Ok(());
        }
        let Some(fact) = facts.get(id).and_then(Value::as_object) else {
            if !require_present && !facts.contains_key(id) {
                return Ok(());
            }
            return Err("Working fact dependency is unavailable".into());
        };
        visiting.insert(id);
        if let Some(sources) = fact.get("sources").and_then(Value::as_array) {
            for source in sources {
                if source["kind"] == "fact" {
                    let dep = source["id"]
                        .as_str()
                        .ok_or("Working fact dependency is unavailable")?;
                    visit(dep, facts, require_present, visited, visiting)?;
                }
            }
        }
        visiting.remove(id);
        visited.insert(id);
        Ok(())
    }

    for id in facts.keys() {
        visit(id, facts, require_present, &mut visited, &mut visiting)?;
    }
    Ok(())
}

/// Project retained fact revisions from one owned snapshot and its acquired sources.
/// Missing dependencies stay visible so owners can repair older evidence.
pub fn project_graph(
    facts: &Map<String, Value>,
    external_state: impl Fn(&Value) -> (&'static str, &'static str),
) -> Option<Vec<Value>> {
    validate_links(facts, false).ok()?;
    let mut projected = HashMap::with_capacity(facts.len());
    for id in facts.keys() {
        project_one(id, facts, &external_state, &mut projected)?;
    }
    facts
        .keys()
        .map(|id| projected.remove(id.as_str()).map(|(_, value)| value))
        .collect()
}

fn project_one<'a>(
    id: &'a str,
    facts: &'a Map<String, Value>,
    external_state: &impl Fn(&Value) -> (&'static str, &'static str),
    projected: &mut HashMap<&'a str, (&'static str, Value)>,
) -> Option<&'static str> {
    if let Some((status, _)) = projected.get(id) {
        return Some(*status);
    }
    let fact = facts.get(id)?.as_object()?;
    let active = fact.get("active")?.as_bool()?;
    let mut states = Vec::new();
    let mut reasons = BTreeSet::new();
    if active {
        for source in fact.get("sources")?.as_array()? {
            let (state, reason) = if source.get("kind")?.as_str()? == "fact" {
                let dep_id = source["id"].as_str()?;
                match facts.get(dep_id).and_then(Value::as_object) {
                    None => ("unavailable", "dependency_unavailable"),
                    Some(dep) if dep.get("revision") != source.get("version") => {
                        ("stale", "dependency_version_changed")
                    }
                    Some(_) => {
                        let state = project_one(dep_id, facts, external_state, projected)?;
                        let reason = if matches!(state, "observed" | "owner_asserted") {
                            ""
                        } else {
                            "dependency_not_current"
                        };
                        (state, reason)
                    }
                }
            } else {
                external_state(source)
            };
            states.push(state.to_owned());
            if !reason.is_empty() {
                reasons.insert(reason);
            }
        }
    }
    let status = derive_fact_status(active, fact.get("kind")?.as_str()?, &states);
    let mut value = fact.clone();
    value.insert("status".into(), json!(status));
    value.insert("sourceStates".into(), json!(states));
    value.insert("reasons".into(), json!(reasons));
    projected.insert(id, (status, Value::Object(value)));
    Some(status)
}

pub fn derive_fact_status(active: bool, kind: &str, source_states: &[String]) -> &'static str {
    if !active {
        "withdrawn"
    } else if source_states.iter().any(|s| s == "unavailable") {
        "unavailable"
    } else if source_states
        .iter()
        .any(|s| s == "stale" || s == "withdrawn")
    {
        "stale"
    } else if kind == "derived" || source_states.iter().any(|s| s == "needs_review") {
        "needs_review"
    } else if kind == "observation" {
        "observed"
    } else {
        "owner_asserted"
    }
}

pub fn assess_dependency(
    fact: Option<&Map<String, Value>>,
    first_revision: i64,
    last_revision: i64,
) -> (&'static str, Vec<&'static str>) {
    let Some(f) = fact else {
        return ("unavailable", vec!["source_unavailable"]);
    };
    let status = f.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "unavailable" {
        return ("unavailable", vec!["source_unavailable"]);
    }
    let rev = f.get("revision").and_then(Value::as_i64).unwrap_or(-1);
    if (first_revision, last_revision) != (rev, rev) {
        return ("changed", vec!["fact_revision_changed"]);
    }
    if status == "stale" || status == "withdrawn" {
        return ("changed", vec!["source_dependency_changed"]);
    }
    if status == "needs_review" {
        return ("needs_review", vec!["source_needs_review"]);
    }
    ("current", Vec::new())
}

pub fn prune_seals(document: &mut Map<String, Value>, source_kind: &str, seal_field: &str) {
    if seal_field == "_toolSources" && !document.contains_key(seal_field) {
        return;
    }
    let mut retained: HashSet<String> = HashSet::new();
    if let Some(Value::Object(facts)) = document.get("facts") {
        for fact in facts.values() {
            if let Some(sources) = fact.get("sources").and_then(Value::as_array) {
                for src in sources {
                    if src.get("kind").and_then(Value::as_str) == Some(source_kind) {
                        retained.insert(canonical_digest(src));
                    }
                }
            }
        }
    }
    let mut kept = Map::new();
    if let Some(Value::Object(seals)) = document.get(seal_field) {
        for (k, v) in seals {
            if retained.contains(k) {
                kept.insert(k.clone(), v.clone());
            }
        }
    }
    document.insert(seal_field.to_string(), Value::Object(kept));
}

pub fn validate_consumer_references(
    facts: &Value,
    max_facts: usize,
) -> Result<Map<String, Value>, String> {
    let Some(arr) = facts.as_array() else {
        return Err("Invalid working fact dependency population".into());
    };
    if arr.is_empty() || arr.len() > max_facts {
        return Err("Invalid working fact dependency population".into());
    }
    let mut result = Map::new();
    for row in arr {
        let Some(obj) = row.as_object() else {
            return Err("Invalid working fact dependency identity".into());
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            return Err("Invalid working fact dependency identity".into());
        };
        let rev = obj
            .get("revision")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let Some(rev) = rev else {
            return Err("Invalid working fact dependency identity".into());
        };
        if id.is_empty() || id.chars().count() > 128 || rev < 1 || result.contains_key(id) {
            return Err("Invalid working fact dependency identity".into());
        }
        result.insert(id.to_string(), json!(rev));
    }
    Ok(result)
}

fn extend_ranges(target: &mut Map<String, Value>, refs: &Map<String, Value>) {
    for (id, rev_val) in refs {
        let rev = rev_val.as_i64().unwrap_or(0);
        let (lo, hi) = target
            .get(id)
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .map(|a| {
                (
                    a[0].as_i64().unwrap_or(rev).min(rev),
                    a[1].as_i64().unwrap_or(rev).max(rev),
                )
            })
            .unwrap_or((rev, rev));
        target.insert(id.clone(), json!([lo, hi]));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_consumer_state(
    document: Option<&Map<String, Value>>,
    version: i64,
    task_id: &str,
    turn_id: &str,
    attempt_id: &str,
    references: &Map<String, Value>,
    max_facts: usize,
    now_ms: i64,
) -> Result<Value, (&'static str, String)> {
    let mut doc = if version == 0 {
        let mut m = Map::new();
        m.insert("taskId".into(), json!(task_id));
        m.insert("turnId".into(), json!(turn_id));
        m.insert("attemptId".into(), json!(attempt_id));
        m.insert("prepared".into(), Value::Object(Map::new()));
        m.insert("confirmed".into(), Value::Object(Map::new()));
        m.insert("uncertain".into(), Value::Object(Map::new()));
        m.insert("pending".into(), Value::Object(Map::new()));
        m.insert("lastConfirmedDigest".into(), json!(""));
        m
    } else {
        let d = document.cloned().unwrap_or_default();
        let existing_turn = d.get("turnId").and_then(Value::as_str).unwrap_or("");
        let existing_attempt = d.get("attemptId").and_then(Value::as_str).unwrap_or("");
        if existing_turn != turn_id || existing_attempt != attempt_id {
            return Err((
                "conflict",
                "Working fact consumer execution identity changed".into(),
            ));
        }
        d
    };

    let previous = doc.clone();
    let existing_pending = doc
        .get("pending")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !existing_pending.is_empty() && &existing_pending != references {
        let mut uncertain = doc
            .get("uncertain")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        extend_ranges(&mut uncertain, &existing_pending);
        doc.insert("uncertain".into(), Value::Object(uncertain));
    }
    doc.insert("pending".into(), Value::Object(references.clone()));
    let mut prepared = doc
        .get("prepared")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    extend_ranges(&mut prepared, references);
    if prepared.len() > max_facts {
        return Err((
            "value",
            "Working fact consumer capacity reached; existing evidence was preserved".into(),
        ));
    }
    doc.insert("prepared".into(), Value::Object(prepared));
    let changed = doc != previous;
    if changed {
        doc.insert("updatedAt".into(), json!(now_ms));
    }
    Ok(json!({"changed": changed, "document": Value::Object(doc)}))
}

pub fn confirm_consumer_state(
    document: Option<&Map<String, Value>>,
    version: i64,
    references: &Map<String, Value>,
    now_ms: i64,
) -> Result<Value, String> {
    let refs_val = Value::Object(references.clone());
    let refs_digest = canonical_digest(&refs_val);
    let mut doc = document.cloned().unwrap_or_default();
    let pending = doc
        .get("pending")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let last_digest = doc
        .get("lastConfirmedDigest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if version != 0 && pending.is_empty() && last_digest == refs_digest {
        return Ok(json!({"changed": false, "document": Value::Object(doc)}));
    }
    if version == 0 || &pending != references {
        return Err("Working fact consumption was not prepared".into());
    }
    let mut confirmed = doc
        .get("confirmed")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    extend_ranges(&mut confirmed, references);
    doc.insert("confirmed".into(), Value::Object(confirmed));
    doc.insert("pending".into(), Value::Object(Map::new()));
    doc.insert("lastConfirmedDigest".into(), Value::String(refs_digest));
    doc.insert("updatedAt".into(), json!(now_ms));
    Ok(json!({"changed": true, "document": Value::Object(doc)}))
}

pub fn project_consumer_dependencies(
    document: &Map<String, Value>,
    current_facts: &HashMap<String, Map<String, Value>>,
) -> Value {
    let prepared = document
        .get("prepared")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let confirmed = document
        .get("confirmed")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pending = document
        .get("pending")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let uncertain_map = document
        .get("uncertain")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut keys: Vec<String> = prepared.keys().cloned().collect();
    keys.sort();

    let mut dependencies = Vec::with_capacity(keys.len());
    let mut uncertain = false;
    let mut requires_revalidation = false;

    for id in keys {
        let prep_arr = prepared[&id].as_array().cloned().unwrap_or_default();
        let prep_first = prep_arr.first().and_then(Value::as_i64).unwrap_or(0);
        let prep_last = prep_arr.get(1).and_then(Value::as_i64).unwrap_or(0);
        let conf_opt = confirmed.get(&id).and_then(Value::as_array);
        let conf_first = conf_opt.and_then(|a| a.first()).and_then(Value::as_i64);
        let conf_last = conf_opt.and_then(|a| a.get(1)).and_then(Value::as_i64);
        let fact = current_facts.get(&id);

        let unconfirmed = pending.contains_key(&id)
            || uncertain_map.contains_key(&id)
            || conf_opt != Some(&prep_arr);
        let mut reasons: Vec<String> = Vec::new();
        if unconfirmed {
            uncertain = true;
            reasons.push("provider_consumption_not_fully_confirmed".into());
        }
        let (mut status, src_reasons) = assess_dependency(fact, prep_first, prep_last);
        reasons.extend(src_reasons.into_iter().map(str::to_string));
        if status == "current" && unconfirmed {
            status = "unconfirmed";
        }
        if matches!(status, "changed" | "unavailable" | "needs_review") {
            requires_revalidation = true;
        }
        let current_rev = fact.and_then(|f| f.get("revision")).and_then(Value::as_i64);
        dependencies.push(json!({
            "id": id,
            "preparedFirstRevision": prep_first,
            "preparedLastRevision": prep_last,
            "confirmedFirstRevision": conf_first,
            "confirmedLastRevision": conf_last,
            "currentRevision": current_rev,
            "status": status,
            "reasons": reasons,
        }));
    }

    json!({
        "taskId": document.get("taskId").cloned().unwrap_or(Value::Null),
        "turnId": document.get("turnId").cloned().unwrap_or(Value::Null),
        "attemptId": document.get("attemptId").cloned().unwrap_or(Value::Null),
        "dependencies": dependencies,
        "requiresRevalidation": requires_revalidation,
        "consumptionUncertain": uncertain,
        "updatedAt": document.get("updatedAt").cloned().unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dependency_cycles() {
        let mut facts = Map::new();
        facts.insert(
            "a".into(),
            json!({"sources": [{"kind": "fact", "id": "b"}]}),
        );
        facts.insert(
            "b".into(),
            json!({"sources": [{"kind": "fact", "id": "a"}]}),
        );
        assert!(assert_acyclic(&facts).is_err());
    }

    #[test]
    fn canonical_digest_matches_python_compact_sorted_sha256() {
        let d1 = canonical_digest(&json!({"b": 1, "a": 2}));
        let d2 = canonical_digest(&json!({"a": 2, "b": 1}));
        assert_eq!(d1, d2);
        assert_eq!(d1.len(), 64);
    }
}

#[cfg(test)]
mod graph_tests {
    use super::*;

    #[test]
    fn graph_reads_report_missing_sources_and_propagate_their_state() {
        let facts = json!({
            "dependent":{"id":"dependent","revision":1,"active":true,"kind":"derived",
                "sources":[{"kind":"fact","id":"intermediate","version":1}]},
            "intermediate":{"id":"intermediate","revision":1,"active":true,"kind":"observation",
                "sources":[{"kind":"fact","id":"missing","version":1}]},
            "independent":{"id":"independent","revision":1,"active":true,"kind":"owner_assertion",
                "sources":[]},
        });
        let facts = facts.as_object().unwrap();
        assert!(assert_acyclic(facts).is_err());
        let rows = project_graph(facts, |_| panic!("No external source expected")).unwrap();
        let row = |id| rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row("intermediate")["status"], "unavailable");
        assert_eq!(
            row("intermediate")["reasons"],
            json!(["dependency_unavailable"])
        );
        assert_eq!(row("dependent")["status"], "unavailable");
        assert_eq!(row("independent")["status"], "owner_asserted");
    }
}
