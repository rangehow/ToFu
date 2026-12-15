//! Golden-wire fixture corpus generator.
//!
//! Derives deterministic minimal wire payloads strictly from the
//! machine-readable contract authorities:
//! - `contracts/events_v1.json` -> `contracts/fixtures/events/<type>.json`
//!   and `contracts/fixtures/push/<type>.json`
//! - `contracts/conversation_sync_v3.yaml` -> `contracts/fixtures/sync_v3/<Schema>.json`
//!   (5 modern + 2 legacy observation + 2 legacy lastRoundUsage attribution = 9)

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Number, Value};

use crate::json::{array, field, object, string, Object};
use crate::output::Output;
use crate::yaml_json::{load_yaml_unique, python_json_ascii_pretty};

pub const EVENTS_CONTRACT: &str = "contracts/events_v1.json";
pub const SYNC_CONTRACT: &str = "contracts/conversation_sync_v3.yaml";
pub const FIXTURES_DIR: &str = "contracts/fixtures";

pub const SYNC_DECODE_BOUNDARIES: &[&str] = &[
    "ConversationSyncSnapshot",
    "ConversationTurnPage",
    "SyncHeartbeat",
    "ConversationChange",
    "SyncResetRequired",
];

pub const SYNC_LEGACY_BOUNDARIES: &[&str] = &["ConversationSyncSnapshot", "ConversationTurnPage"];

pub const LEGACY_OBSERVATION_SUFFIX: &str = ".legacy-observation-attempt-id";
pub const LEGACY_LAST_ROUND_USAGE_ATTRIBUTION_SUFFIX: &str = ".legacy-last-round-usage-attribution";

fn field_sample(kind: &str, allowed_kinds: &HashSet<&str>) -> Result<Value, String> {
    for alternative in kind.split('|').map(str::trim) {
        if alternative == "None" {
            continue;
        }
        if !allowed_kinds.contains(alternative) {
            return Err(format!("unknown FieldSpec kind alternative: {kind:?}"));
        }
        return match alternative {
            "str" => Ok(Value::String("s".into())),
            "int" => Ok(Value::Number(Number::from(1))),
            "number" => Ok(json!(1.5)),
            "bool" => Ok(Value::Bool(true)),
            "dict" => Ok(Value::Object(Map::new())),
            "list" => Ok(Value::Array(Vec::new())),
            other => Err(format!("unsupported FieldSpec kind: {other:?}")),
        };
    }
    Ok(Value::Null)
}

fn pattern_sample(pattern: &str, schema_name: &str) -> Result<String, String> {
    let sample = match pattern {
        "^[a-f0-9]{24}$" => "a".repeat(24),
        "^[a-f0-9]{32}$" => "a".repeat(32),
        "^[a-f0-9]{64}$" => "a".repeat(64),
        "^plan_[0-9a-f]{24}$" => format!("plan_{}", "a".repeat(24)),
        "^[0-9a-f]{24}$" => "a".repeat(24),
        "^[0-9a-f]{64}$" => "a".repeat(64),
        "^sha256:[0-9a-f]{64}$" => format!("sha256:{}", "a".repeat(64)),
        "^[A-Za-z0-9][A-Za-z0-9._:~-]*$" => "s".to_string(),
        "^[a-z][a-z0-9._-]{0,127}$" => "cinema.starter".to_string(),
        "^S[1-9][0-9]{0,5}$" => "S1".to_string(),
        "^M[1-9][0-9]{0,5}$" => "M1".to_string(),
        _ => {
            return Err(format!(
                "pattern string needs an explicit matching sample in _PATTERN_SAMPLES: {schema_name} ({pattern:?})"
            ));
        }
    };
    Ok(sample)
}

pub fn sample_openapi(schemas: &Object, schema: &Value, stack: &[String]) -> Result<Value, String> {
    let Some(obj) = schema.as_object() else {
        return Ok(Value::Null);
    };
    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        let prefix = "#/components/schemas/";
        let target_name = reference
            .strip_prefix(prefix)
            .ok_or_else(|| format!("unknown schema reference: {reference:?}"))?;
        if stack.iter().any(|item| item == target_name) {
            return Ok(Value::Object(Map::new()));
        }
        let target = schemas
            .get(target_name)
            .ok_or_else(|| format!("unknown schema reference: {reference:?}"))?;
        let mut next_stack = stack.to_vec();
        next_stack.push(target_name.to_string());
        return sample_openapi(schemas, target, &next_stack);
    }
    if let Some(constant) = obj.get("const") {
        return Ok(constant.clone());
    }
    if let Some(choices) = obj.get("enum").and_then(Value::as_array) {
        if let Some(first) = choices.first() {
            return Ok(first.clone());
        }
    }
    for variants_key in ["oneOf", "anyOf"] {
        if let Some(variants) = obj.get(variants_key).and_then(Value::as_array) {
            if let Some(first) = variants.first() {
                return sample_openapi(schemas, first, stack);
            }
        }
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("null") => return Ok(Value::Null),
        Some("string") => {
            if let Some(pattern) = obj.get("pattern").and_then(Value::as_str) {
                let current = stack.last().map(String::as_str).unwrap_or("");
                return Ok(Value::String(pattern_sample(pattern, current)?));
            }
            let minimum = obj
                .get("minLength")
                .and_then(Value::as_i64)
                .map(|n| n.max(1) as usize)
                .unwrap_or(1);
            let mut value = "s".repeat(minimum);
            if let Some(maximum) = obj.get("maxLength").and_then(Value::as_i64) {
                let cap = maximum.max(0) as usize;
                value.truncate(cap);
            }
            return Ok(Value::String(value));
        }
        Some("integer") => {
            let mut value: i64 = 1;
            if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
                if (value as f64) < min {
                    value = min as i64;
                }
            }
            if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
                if (value as f64) > max {
                    value = max as i64;
                }
            }
            return Ok(Value::Number(Number::from(value)));
        }
        Some("number") => {
            let mut value: f64 = 1.5;
            if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
                if value < min {
                    value = min;
                }
            }
            if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
                if value > max {
                    value = max;
                }
            }
            return Ok(json!(value));
        }
        Some("boolean") => return Ok(Value::Bool(true)),
        Some("array") => {
            let items_schema = obj.get("items").unwrap_or(&Value::Null);
            let mut count = obj
                .get("minItems")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .unwrap_or(1) as usize;
            if let Some(max) = obj.get("maxItems").and_then(Value::as_i64) {
                count = count.min(max.max(0) as usize);
            }
            let mut list = Vec::with_capacity(count);
            for _ in 0..count {
                list.push(sample_openapi(schemas, items_schema, stack)?);
            }
            return Ok(Value::Array(list));
        }
        Some("object") => {}
        None if obj.contains_key("properties") => {}
        _ => return Ok(Value::Object(Map::new())),
    }

    if let Some(properties) = obj.get("properties").and_then(Value::as_object) {
        let mut out = Map::with_capacity(properties.len());
        for (name, child) in properties {
            if child.get("x-tofu-fixture-skip").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            out.insert(name.clone(), sample_openapi(schemas, child, stack)?);
        }
        return Ok(Value::Object(out));
    }
    if let (Some(minimum), Some(additional)) = (
        obj.get("minProperties").and_then(Value::as_i64),
        obj.get("additionalProperties").filter(|v| v.is_object()),
    ) {
        if minimum > 0 {
            let key = match obj.get("propertyNames").filter(|v| v.is_object()) {
                Some(key_schema) => match sample_openapi(schemas, key_schema, stack)? {
                    Value::String(s) => s,
                    _ => "k".to_string(),
                },
                None => "k".to_string(),
            };
            let value = sample_openapi(schemas, additional, stack)?;
            let mut out = Map::new();
            out.insert(key, value);
            return Ok(Value::Object(out));
        }
    }
    Ok(Value::Object(Map::new()))
}

fn strip_observation_attempt_ids(payload: &mut Value) -> usize {
    let mut stripped = 0usize;
    let Some(turns) = payload.get_mut("turns").and_then(Value::as_array_mut) else {
        return 0;
    };
    for turn in turns {
        let Some(observations) = turn
            .get_mut("projection")
            .and_then(|p| p.get_mut("timingTrace"))
            .and_then(|t| t.get_mut("clientObservations"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for observation in observations {
            if let Some(obj) = observation.as_object_mut() {
                if obj.shift_remove("attemptId").is_some() {
                    stripped += 1;
                }
            }
        }
    }
    stripped
}

fn inject_last_round_usage_attribution(payload: &mut Value) -> usize {
    let mut injected = 0usize;
    let Some(turns) = payload.get_mut("turns").and_then(Value::as_array_mut) else {
        return 0;
    };
    for turn in turns {
        let Some(usage) = turn
            .get_mut("projection")
            .and_then(|p| p.get_mut("lastRoundUsage"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        usage.insert("subscriptionProvider".into(), Value::String("codex".into()));
        usage.insert(
            "accountId".into(),
            Value::String(format!("oa_{}", "a".repeat(32))),
        );
        injected += 1;
    }
    injected
}

pub fn render_relative_map(
    events_json: &str,
    sync_yaml: &str,
) -> Result<BTreeMap<String, String>, String> {
    let events_doc: Value =
        serde_json::from_str(events_json).map_err(|error| format!("{EVENTS_CONTRACT}: {error}"))?;
    let events_root = object(&events_doc, EVENTS_CONTRACT)?;
    let field_kinds_val = array(
        field(events_root, "fieldKinds", EVENTS_CONTRACT)?,
        "fieldKinds",
    )?;
    let mut allowed_kinds: HashSet<&str> = HashSet::with_capacity(field_kinds_val.len());
    for item in field_kinds_val {
        allowed_kinds.insert(string(item, "fieldKind")?);
    }

    let mut payloads: BTreeMap<String, Value> = BTreeMap::new();

    for (section, prefix) in [("events", "events"), ("pushFrames", "push")] {
        for spec_val in array(field(events_root, section, EVENTS_CONTRACT)?, section)? {
            let spec = object(spec_val, section)?;
            let Some(schema_val) = spec.get("schema") else {
                continue;
            };
            if schema_val.is_null() {
                continue;
            }
            let event_type = string(field(spec, "type", section)?, "type")?;
            let mut row = Map::new();
            row.insert("type".into(), Value::String(event_type.to_string()));
            for field_val in array(schema_val, "schema")? {
                let f = object(field_val, "schema field")?;
                let name = string(field(f, "name", "schema field")?, "name")?;
                let kind = string(field(f, "kind", "schema field")?, "kind")?;
                row.insert(name.to_string(), field_sample(kind, &allowed_kinds)?);
            }
            payloads.insert(format!("{prefix}/{event_type}.json"), Value::Object(row));
        }
    }

    let sync_doc = load_yaml_unique(sync_yaml, SYNC_CONTRACT)?;
    let sync_root = object(&sync_doc, SYNC_CONTRACT)?;
    let components = object(field(sync_root, "components", SYNC_CONTRACT)?, "components")?;
    let schemas = object(field(components, "schemas", SYNC_CONTRACT)?, "schemas")?;

    let mut sync_modern: BTreeMap<String, Value> = BTreeMap::new();
    for &schema_name in SYNC_DECODE_BOUNDARIES {
        let schema = schemas
            .get(schema_name)
            .ok_or_else(|| format!("{SYNC_CONTRACT}: missing schema {schema_name:?}"))?;
        let payload = sample_openapi(schemas, schema, &[schema_name.to_string()])?;
        sync_modern.insert(schema_name.to_string(), payload.clone());
        payloads.insert(format!("sync_v3/{schema_name}.json"), payload);
    }

    for &schema_name in SYNC_LEGACY_BOUNDARIES {
        let mut legacy = sync_modern[schema_name].clone();
        if strip_observation_attempt_ids(&mut legacy) == 0 {
            return Err(format!(
                "{schema_name}: legacy fixture is vacuous — the sampled modern payload carried no clientObservation attemptId to strip"
            ));
        }
        payloads.insert(
            format!("sync_v3/{schema_name}{LEGACY_OBSERVATION_SUFFIX}.json"),
            legacy,
        );
    }

    for &schema_name in SYNC_LEGACY_BOUNDARIES {
        let mut legacy = sync_modern[schema_name].clone();
        if inject_last_round_usage_attribution(&mut legacy) == 0 {
            return Err(format!(
                "{schema_name}: legacy lastRoundUsage fixture is vacuous — the sampled modern payload carried no lastRoundUsage object"
            ));
        }
        payloads.insert(
            format!("sync_v3/{schema_name}{LEGACY_LAST_ROUND_USAGE_ATTRIBUTION_SUFFIX}.json"),
            legacy,
        );
    }

    let mut rendered = BTreeMap::new();
    for (rel, payload) in payloads {
        let mut text = python_json_ascii_pretty(&payload, true)?;
        text.push('\n');
        rendered.insert(rel, text);
    }
    Ok(rendered)
}

pub fn render_outputs(events_json: &str, sync_yaml: &str) -> Result<Vec<Output>, String> {
    let map = render_relative_map(events_json, sync_yaml)?;
    Ok(map
        .into_iter()
        .map(|(rel, text)| Output::owned(format!("{FIXTURES_DIR}/{rel}"), text))
        .collect())
}

/// Find committed JSON files under `contracts/fixtures` that are not in `expected_paths`.
pub fn find_orphan_fixtures(
    root: &Path,
    expected_paths: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let fixtures_root = root.join(FIXTURES_DIR);
    if !fixtures_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut orphans = Vec::new();
    let mut stack = vec![fixtures_root];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read_dir: {error}"))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|s| s.to_str()) == Some("json") {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|error| format!("strip_prefix: {error}"))?
                    .to_string_lossy()
                    .replace('\\', "/");
                if !expected_paths.contains(&rel) {
                    orphans.push(rel);
                }
            }
        }
    }
    orphans.sort();
    Ok(orphans)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn minimal_sync_yaml(with_attempt_id: bool, with_last_round_usage: bool) -> String {
        let mut obs_props = Map::new();
        if with_attempt_id {
            obs_props.insert("attemptId".into(), json!({"type": "string"}));
        }
        obs_props.insert("event".into(), json!({"type": "string"}));

        let mut proj_props = Map::new();
        if with_last_round_usage {
            proj_props.insert(
                "lastRoundUsage".into(),
                json!({
                    "type": "object",
                    "properties": {"inputTokens": {"type": "integer"}}
                }),
            );
        }
        proj_props.insert(
            "timingTrace".into(),
            json!({
                "type": "object",
                "properties": {
                    "clientObservations": {
                        "type": "array",
                        "items": {"$ref": "#/components/schemas/ClientObservation"}
                    }
                }
            }),
        );

        json!({
            "openapi": "3.1.0",
            "components": {
                "schemas": {
                    "ClientObservation": {"type": "object", "properties": obs_props},
                    "TurnProjection": {"type": "object", "properties": proj_props},
                    "TurnItem": {
                        "type": "object",
                        "properties": {
                            "projection": {"$ref": "#/components/schemas/TurnProjection"}
                        }
                    },
                    "ConversationSyncSnapshot": {
                        "type": "object",
                        "properties": {
                            "turns": {
                                "type": "array",
                                "items": {"$ref": "#/components/schemas/TurnItem"}
                            }
                        }
                    },
                    "ConversationTurnPage": {
                        "type": "object",
                        "properties": {
                            "turns": {
                                "type": "array",
                                "items": {"$ref": "#/components/schemas/TurnItem"}
                            }
                        }
                    },
                    "SyncHeartbeat": {
                        "type": "object",
                        "properties": {"seq": {"type": "integer"}}
                    },
                    "ConversationChange": {
                        "type": "object",
                        "properties": {"conversationId": {"type": "string"}}
                    },
                    "SyncResetRequired": {
                        "type": "object",
                        "properties": {"reason": {"const": "gap"}}
                    }
                }
            }
        })
        .to_string()
    }

    #[test]
    fn sample_openapi_handles_refs_cycles_bounds_patterns_and_skips() {
        let schemas = json!({
            "Node": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "pattern": "^plan_[0-9a-f]{24}$"},
                    "digest": {"type": "string", "pattern": "^sha256:[0-9a-f]{64}$"},
                    "source": {"type": "string", "pattern": "^S[1-9][0-9]{0,5}$"},
                    "method": {"type": "string", "pattern": "^M[1-9][0-9]{0,5}$"},
                    "child": {"$ref": "#/components/schemas/Node"},
                    "skipped": {"type": "string", "x-tofu-fixture-skip": true},
                    "clampedStr": {"type": "string", "minLength": 5, "maxLength": 3},
                    "clampedInt": {"type": "integer", "minimum": 10, "maximum": 20},
                    "clampedNum": {"type": "number", "maximum": 0.5},
                    "choice": {"enum": ["first", "second"]},
                    "union": {"oneOf": [{"const": "fixed"}, {"type": "integer"}]},
                    "boundedArr": {
                        "type": "array",
                        "minItems": 3,
                        "maxItems": 2,
                        "items": {"type": "boolean"}
                    },
                    "dynamicMap": {
                        "type": "object",
                        "minProperties": 1,
                        "propertyNames": {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9._:~-]*$"},
                        "additionalProperties": {"type": "integer"}
                    }
                }
            }
        });
        let schemas_obj = schemas.as_object().unwrap();
        let sample = sample_openapi(
            schemas_obj,
            &json!({"$ref": "#/components/schemas/Node"}),
            &[],
        )
        .expect("sample_openapi succeeds");

        assert_eq!(sample["id"], format!("plan_{}", "a".repeat(24)));
        assert_eq!(sample["digest"], format!("sha256:{}", "a".repeat(64)));
        assert_eq!(sample["source"], "S1");
        assert_eq!(sample["method"], "M1");
        assert_eq!(sample["child"], json!({}), "cycle breaks with empty object");
        assert!(
            sample.get("skipped").is_none(),
            "x-tofu-fixture-skip omitted"
        );
        assert_eq!(sample["clampedStr"], "sss");
        assert_eq!(sample["clampedInt"], 10);
        assert_eq!(sample["clampedNum"], 0.5);
        assert_eq!(sample["choice"], "first");
        assert_eq!(sample["union"], "fixed");
        assert_eq!(sample["boundedArr"], json!([true, true]));
        assert_eq!(sample["dynamicMap"], json!({"s": 1}));
    }

    #[test]
    fn sample_openapi_refuses_unknown_refs_and_unknown_patterns() {
        let empty = Map::new();
        let bad_prefix = sample_openapi(&empty, &json!({"$ref": "#/defs/Foo"}), &[]).unwrap_err();
        assert_eq!(bad_prefix, "unknown schema reference: \"#/defs/Foo\"");

        let missing_ref = sample_openapi(
            &empty,
            &json!({"$ref": "#/components/schemas/Missing"}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            missing_ref,
            "unknown schema reference: \"#/components/schemas/Missing\""
        );

        let bad_pattern = sample_openapi(
            &empty,
            &json!({"type": "string", "pattern": "^custom-[0-9]+$"}),
            &["CustomField".into()],
        )
        .unwrap_err();
        assert!(
            bad_pattern.contains("CustomField") && bad_pattern.contains("^custom-[0-9]+$"),
            "unexpected pattern error: {bad_pattern}"
        );
    }

    #[test]
    fn render_relative_map_is_deterministic_and_synthesizes_legacy_variants() {
        let events_json = json!({
            "fieldKinds": ["str", "int", "number", "bool", "dict", "list", "None"],
            "events": [
                {"type": "uncontracted", "schema": null},
                {
                    "type": "z_event",
                    "schema": [
                        {"name": "label", "kind": "None | str"},
                        {"name": "count", "kind": "int"},
                        {"name": "score", "kind": "number"},
                        {"name": "flag", "kind": "bool"},
                        {"name": "meta", "kind": "dict"},
                        {"name": "items", "kind": "list"},
                        {"name": "nothing", "kind": "None"}
                    ]
                },
                {
                    "type": "a_event",
                    "schema": [{"name": "ok", "kind": "bool"}]
                }
            ],
            "pushFrames": [
                {"type": "ping", "schema": [{"name": "seq", "kind": "int"}]},
                {"type": "ignored"}
            ]
        })
        .to_string();

        let sync_yaml = minimal_sync_yaml(true, true);
        let rendered = render_relative_map(&events_json, &sync_yaml).expect("render map");
        let keys: Vec<&str> = rendered.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "events/a_event.json",
                "events/z_event.json",
                "push/ping.json",
                "sync_v3/ConversationChange.json",
                "sync_v3/ConversationSyncSnapshot.json",
                "sync_v3/ConversationSyncSnapshot.legacy-last-round-usage-attribution.json",
                "sync_v3/ConversationSyncSnapshot.legacy-observation-attempt-id.json",
                "sync_v3/ConversationTurnPage.json",
                "sync_v3/ConversationTurnPage.legacy-last-round-usage-attribution.json",
                "sync_v3/ConversationTurnPage.legacy-observation-attempt-id.json",
                "sync_v3/SyncHeartbeat.json",
                "sync_v3/SyncResetRequired.json",
            ]
        );
        for (rel, text) in &rendered {
            assert!(text.ends_with('\n'), "{rel} must end with newline");
        }

        // Legacy observation variant stripped attemptId; modern kept it.
        let modern: Value =
            serde_json::from_str(&rendered["sync_v3/ConversationSyncSnapshot.json"]).unwrap();
        let legacy_obs: Value = serde_json::from_str(
            &rendered["sync_v3/ConversationSyncSnapshot.legacy-observation-attempt-id.json"],
        )
        .unwrap();
        assert_eq!(
            modern["turns"][0]["projection"]["timingTrace"]["clientObservations"][0]["attemptId"],
            "s"
        );
        assert!(
            legacy_obs["turns"][0]["projection"]["timingTrace"]["clientObservations"][0]
                .get("attemptId")
                .is_none()
        );

        // Legacy lastRoundUsage attribution variant injected subscriptionProvider + accountId.
        let legacy_usage: Value = serde_json::from_str(
            &rendered["sync_v3/ConversationSyncSnapshot.legacy-last-round-usage-attribution.json"],
        )
        .unwrap();
        assert_eq!(
            legacy_usage["turns"][0]["projection"]["lastRoundUsage"]["subscriptionProvider"],
            "codex"
        );
        assert_eq!(
            legacy_usage["turns"][0]["projection"]["lastRoundUsage"]["accountId"],
            format!("oa_{}", "a".repeat(32))
        );

        // render_outputs prefixes every path with contracts/fixtures/.
        let outputs = render_outputs(&events_json, &sync_yaml).expect("render outputs");
        assert_eq!(outputs.len(), rendered.len());
        assert_eq!(outputs[0].path, "contracts/fixtures/events/a_event.json");
    }

    #[test]
    fn render_relative_map_refuses_unknown_kinds_missing_schemas_and_vacuous_legacy() {
        let sync_yaml = minimal_sync_yaml(true, true);
        let bad_kind_events = json!({
            "fieldKinds": ["str"],
            "events": [{"type": "bad", "schema": [{"name": "x", "kind": "float"}]}],
            "pushFrames": []
        })
        .to_string();
        let err = render_relative_map(&bad_kind_events, &sync_yaml).unwrap_err();
        assert_eq!(err, "unknown FieldSpec kind alternative: \"float\"");

        let ok_events = json!({
            "fieldKinds": ["str"],
            "events": [],
            "pushFrames": []
        })
        .to_string();
        let missing_schema_err = render_relative_map(
            &ok_events,
            "openapi: \"3.1.0\"\ncomponents:\n  schemas: {}\n",
        )
        .unwrap_err();
        assert_eq!(
            missing_schema_err,
            "contracts/conversation_sync_v3.yaml: missing schema \"ConversationSyncSnapshot\""
        );

        let no_attempt_id_err =
            render_relative_map(&ok_events, &minimal_sync_yaml(false, true)).unwrap_err();
        assert!(
            no_attempt_id_err.contains("legacy fixture is vacuous"),
            "unexpected error: {no_attempt_id_err}"
        );

        let no_usage_err =
            render_relative_map(&ok_events, &minimal_sync_yaml(true, false)).unwrap_err();
        assert!(
            no_usage_err.contains("legacy lastRoundUsage fixture is vacuous"),
            "unexpected error: {no_usage_err}"
        );
    }

    #[test]
    fn find_orphan_fixtures_detects_sorted_unexpected_json_files_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Missing directory yields empty vec rather than error.
        assert!(find_orphan_fixtures(root, &HashSet::new())
            .unwrap()
            .is_empty());

        fs::create_dir_all(root.join("contracts/fixtures/events")).unwrap();
        fs::create_dir_all(root.join("contracts/fixtures/push")).unwrap();
        fs::write(root.join("contracts/fixtures/events/keep.json"), "{}\n").unwrap();
        fs::write(root.join("contracts/fixtures/events/z_orphan.json"), "{}\n").unwrap();
        fs::write(root.join("contracts/fixtures/push/a_orphan.json"), "{}\n").unwrap();
        fs::write(root.join("contracts/fixtures/events/README.txt"), "note\n").unwrap();

        let expected = HashSet::from(["contracts/fixtures/events/keep.json".to_string()]);
        let orphans = find_orphan_fixtures(root, &expected).expect("orphan scan");
        assert_eq!(
            orphans,
            vec![
                "contracts/fixtures/events/z_orphan.json",
                "contracts/fixtures/push/a_orphan.json",
            ]
        );
    }

    #[test]
    fn committed_contracts_produce_zero_orphans_and_exact_fixture_bytes() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let events = fs::read_to_string(root.join(EVENTS_CONTRACT)).expect("events_v1.json");
        let sync = fs::read_to_string(root.join(SYNC_CONTRACT)).expect("conversation_sync_v3.yaml");
        let outputs = render_outputs(&events, &sync).expect("render committed fixtures");
        let expected: HashSet<String> = outputs.iter().map(|o| o.path.to_string()).collect();
        assert!(
            find_orphan_fixtures(&root, &expected)
                .expect("orphan check")
                .is_empty(),
            "committed fixture directory must contain zero orphans"
        );
        for output in &outputs {
            let committed = fs::read_to_string(root.join(output.path.as_ref()))
                .unwrap_or_else(|e| panic!("missing committed fixture {}: {e}", output.path));
            assert_eq!(output.text, committed, "drift in {}", output.path);
        }
    }
}
