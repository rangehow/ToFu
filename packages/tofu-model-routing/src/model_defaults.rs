//! Declared Model defaults, spelling-identity resolution, and application,
//! ported from `packages/tofu-model-routing/src`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::error::RoutingError;
use crate::inference::{resolve_inference_profile, validate_inference_profile};
use crate::json_util::{as_plain_object, validate_identifier};

pub const OFFICIAL_MODEL_FACTS: &[&str] = &[
    "capabilities",
    "context_window",
    "quality_rank",
    "inference_profile",
    "list_pricing",
];

pub fn spelling_key(model_id: &str) -> String {
    let mut out = String::with_capacity(model_id.len());
    for c in model_id.chars() {
        if c.is_whitespace() || matches!(c, '.' | '_' | '-') {
            continue;
        }
        if c == 'ß' || c == 'ẞ' {
            out.push_str("ss");
        } else {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

pub fn spelling_identity(creator_id: &str, model_id: &str) -> (String, String) {
    (creator_id.to_owned(), spelling_key(model_id))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelDefaultsEntry {
    pub profile: Value,
    pub previous: Vec<Value>,
}

#[derive(Clone, Debug, Default)]
pub struct ModelDefaultsTable {
    pub exact: BTreeMap<(String, String), ModelDefaultsEntry>,
    pub spelling: BTreeMap<(String, String), Vec<(String, String)>>,
}

impl ModelDefaultsTable {
    pub fn parse(source: &str) -> Result<Self, RoutingError> {
        if source.len() > 262_144 {
            return Err(RoutingError::value_error(
                "model inference defaults exceed 256 KiB",
            ));
        }
        let data: Value = serde_json::from_str(source)
            .map_err(|e| RoutingError::value_error(format!("invalid defaults json: {e}")))?;
        let Some(obj) = as_plain_object(&data) else {
            return Err(RoutingError::value_error(
                "invalid model inference defaults version",
            ));
        };
        if obj.get("contract_version").and_then(Value::as_str)
            != Some("tofu.model-inference-defaults/v1")
        {
            return Err(RoutingError::value_error(
                "invalid model inference defaults version",
            ));
        }
        let groups = obj
            .get("groups")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if groups.len() > 128 {
            return Err(RoutingError::value_error(
                "too many model inference default groups",
            ));
        }
        let mut exact: BTreeMap<(String, String), ModelDefaultsEntry> = BTreeMap::new();
        for group in &groups {
            let Some(gobj) = as_plain_object(group) else {
                return Err(RoutingError::value_error("invalid default group"));
            };
            let raw_prof = gobj
                .get("inference_profile")
                .ok_or_else(|| RoutingError::value_error("missing inference_profile"))?;
            let profile = Value::Object(validate_inference_profile(raw_prof, "inference_profile")?);
            let mut previous = Vec::new();
            if let Some(prev_val) = gobj.get("previous_profiles") {
                let Some(prev_arr) = prev_val.as_array() else {
                    return Err(RoutingError::value_error(
                        "too many superseded model inference profiles",
                    ));
                };
                if prev_arr.len() > 8 {
                    return Err(RoutingError::value_error(
                        "too many superseded model inference profiles",
                    ));
                }
                for p in prev_arr {
                    previous.push(Value::Object(validate_inference_profile(
                        p,
                        "inference_profile",
                    )?));
                }
            }
            if previous.iter().any(|p| p == &profile) {
                return Err(RoutingError::value_error(
                    "current model inference default is also listed as superseded",
                ));
            }
            let creator_id = gobj.get("creator_id");
            let model_ids = gobj
                .get("model_ids")
                .and_then(Value::as_array)
                .ok_or_else(|| RoutingError::value_error("missing model_ids"))?;
            for model_id in model_ids {
                let c = validate_identifier(creator_id, "model.creator_id")?;
                let m = validate_identifier(Some(model_id), "model.model_id")?;
                let key = (c, m);
                if exact.contains_key(&key) || exact.len() >= 2048 {
                    return Err(RoutingError::value_error(
                        "duplicate or excessive model inference default identities",
                    ));
                }
                exact.insert(
                    key,
                    ModelDefaultsEntry {
                        profile: profile.clone(),
                        previous: previous.clone(),
                    },
                );
            }
        }
        let mut spelling: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for key in exact.keys() {
            spelling
                .entry(spelling_identity(&key.0, &key.1))
                .or_default()
                .push(key.clone());
        }
        Ok(Self { exact, spelling })
    }

    pub fn resolve(&self, creator_id: &str, model_id: &str) -> Option<&ModelDefaultsEntry> {
        let exact_key = (creator_id.to_owned(), model_id.to_owned());
        if let Some(entry) = self.exact.get(&exact_key) {
            return Some(entry);
        }
        let sp_key = spelling_identity(creator_id, model_id);
        let twins = self.spelling.get(&sp_key)?;
        if twins.is_empty() {
            return None;
        }
        let first = self.exact.get(&twins[0])?;
        if twins[1..].iter().all(|t| self.exact.get(t) == Some(first)) {
            Some(first)
        } else {
            None
        }
    }

    /// Overlay an authoritative `inference_profile` entry from an active signed
    /// cloud model catalog bundle without mutating static files on disk.
    pub fn insert_overlay_exact(&mut self, creator_id: &str, model_id: &str, profile: Value) {
        if creator_id.trim().is_empty() || model_id.trim().is_empty() {
            return;
        }
        let Ok(validated) = validate_inference_profile(&profile, "overlay.inference_profile")
        else {
            return;
        };
        let key = (creator_id.to_owned(), model_id.to_owned());
        let sp = spelling_identity(creator_id, model_id);
        let twins = self.spelling.entry(sp).or_default();
        if !twins.contains(&key) {
            twins.push(key.clone());
        }
        self.exact.insert(
            key,
            ModelDefaultsEntry {
                profile: Value::Object(validated),
                previous: Vec::new(),
            },
        );
    }
}

/// Apply declared model defaults onto `model` in place without overriding owner edits.
pub fn apply_model_defaults(
    model: &mut Map<String, Value>,
    baseline: Option<&Value>,
    table: &ModelDefaultsTable,
) -> Result<bool, RoutingError> {
    let creator = validate_identifier(model.get("creator_id"), "model.creator_id")?;
    let model_id = validate_identifier(model.get("model_id"), "model.model_id")?;
    let (mut defaults, previous) = match table.resolve(&creator, &model_id) {
        Some(entry) => (entry.profile.clone(), entry.previous.clone()),
        None => (Value::Object(Map::new()), Vec::new()),
    };
    if let Some(base) = baseline {
        if !base.is_null() {
            let mut m_wrap = Map::new();
            m_wrap.insert("inference_profile".into(), defaults);
            let merged =
                resolve_inference_profile(Some(&Value::Object(m_wrap)), Some(base), None, None)?;
            defaults = Value::Object(merged);
        }
    }
    if defaults.as_object().is_none_or(Map::is_empty) {
        return Ok(false);
    }
    let current = match model.get("inference_profile") {
        Some(Value::Object(map)) if !map.is_empty() => Value::Object(map.clone()),
        _ => Value::Object(Map::new()),
    };
    let effective_current =
        if !current.as_object().unwrap().is_empty() && previous.iter().any(|p| p == &current) {
            Value::Object(Map::new())
        } else {
            current.clone()
        };
    let mut m_wrap = Map::new();
    m_wrap.insert("inference_profile".into(), defaults);
    let mut o_wrap = Map::new();
    o_wrap.insert("inference_profile".into(), effective_current);
    let resolved = Value::Object(resolve_inference_profile(
        Some(&Value::Object(m_wrap)),
        Some(&Value::Object(o_wrap)),
        None,
        None,
    )?);
    if resolved == current {
        return Ok(false);
    }
    model.insert("inference_profile".into(), resolved);
    Ok(true)
}

type ModelIdPair = (String, String);
type SpellingRowEntry = (ModelIdPair, Value);

/// Group rows by spelling identity, preserving first-seen exact identity per group.
pub fn index_spelling_identities(rows: &[Value]) -> BTreeMap<ModelIdPair, Vec<Value>> {
    let mut grouped: BTreeMap<ModelIdPair, Vec<SpellingRowEntry>> = BTreeMap::new();
    for row in rows {
        let Some(obj) = as_plain_object(row) else {
            continue;
        };
        let Some(c) = obj.get("creator_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(m) = obj.get("model_id").and_then(Value::as_str) else {
            continue;
        };
        let exact = (c.to_owned(), m.to_owned());
        let sp = spelling_identity(c, m);
        let bucket = grouped.entry(sp).or_default();
        if !bucket.iter().any(|(k, _)| *k == exact) {
            bucket.push((exact, row.clone()));
        }
    }
    grouped
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().map(|(_, row)| row).collect()))
        .collect()
}

fn borrowed_facts(row: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(obj) = as_plain_object(row) {
        for &fact in OFFICIAL_MODEL_FACTS {
            if let Some(v) = obj.get(fact) {
                out.insert(fact.to_owned(), v.clone());
            }
        }
    }
    out
}

pub fn unique_spelling_row<'a>(
    index: &'a BTreeMap<(String, String), Vec<Value>>,
    creator_id: Option<&str>,
    model_id: &str,
) -> Option<&'a Value> {
    let creator_id = creator_id.filter(|c| !c.is_empty())?;
    let candidates = index.get(&spelling_identity(creator_id, model_id))?;
    if candidates.is_empty() {
        return None;
    }
    let first_facts = borrowed_facts(&candidates[0]);
    if candidates[1..]
        .iter()
        .all(|other| borrowed_facts(other) == first_facts)
    {
        Some(&candidates[0])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_profile(default_effort: &str) -> Value {
        json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "supported_efforts": ["low", "medium", "high"],
                "default_effort": default_effort,
            }
        })
    }

    #[test]
    fn spelling_key_strips_separators_case_folds_and_normalizes_eszett() {
        assert_eq!(spelling_key("GPT-5.4_Pro "), "gpt54pro");
        assert_eq!(spelling_key("gpt_5-4.pro"), "gpt54pro");
        assert_eq!(spelling_key("Groß-Modell ẞ"), "grossmodellss");
        assert_eq!(
            spelling_identity("openai", "gpt-5.4"),
            ("openai".to_owned(), "gpt54".to_owned())
        );
    }

    #[test]
    fn parse_validates_version_size_groups_superseded_and_duplicates() {
        // Oversized input refused.
        let huge = " ".repeat(262_145);
        let err = ModelDefaultsTable::parse(&huge).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(err.message, "model inference defaults exceed 256 KiB");

        // Bad JSON refused.
        let err = ModelDefaultsTable::parse("{bad").unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.starts_with("invalid defaults json:"));

        // Wrong contract version refused.
        let err =
            ModelDefaultsTable::parse(&json!({"contract_version": "v0"}).to_string()).unwrap_err();
        assert_eq!(err.message, "invalid model inference defaults version");

        // > 128 groups refused.
        let too_many_groups: Vec<Value> = (0..129)
            .map(|i| {
                json!({
                    "creator_id": "openai",
                    "model_ids": [format!("m-{i}")],
                    "inference_profile": sample_profile("medium"),
                })
            })
            .collect();
        let err = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": too_many_groups,
            })
            .to_string(),
        )
        .unwrap_err();
        assert_eq!(err.message, "too many model inference default groups");

        // > 8 previous_profiles refused.
        let err = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": [{
                    "creator_id": "openai",
                    "model_ids": ["gpt-5"],
                    "inference_profile": sample_profile("high"),
                    "previous_profiles": vec![sample_profile("low"); 9],
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert_eq!(err.message, "too many superseded model inference profiles");

        // Current profile listed in previous_profiles refused.
        let err = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": [{
                    "creator_id": "openai",
                    "model_ids": ["gpt-5"],
                    "inference_profile": sample_profile("high"),
                    "previous_profiles": [sample_profile("high")],
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "current model inference default is also listed as superseded"
        );

        // Duplicate exact identity refused.
        let err = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": [
                    {
                        "creator_id": "openai",
                        "model_ids": ["gpt-5"],
                        "inference_profile": sample_profile("medium"),
                    },
                    {
                        "creator_id": "openai",
                        "model_ids": ["gpt-5"],
                        "inference_profile": sample_profile("high"),
                    }
                ]
            })
            .to_string(),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "duplicate or excessive model inference default identities"
        );
    }

    #[test]
    fn resolve_matches_exact_and_agreeing_twins_but_rejects_conflicting_twins() {
        let table = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": [
                    {
                        "creator_id": "openai",
                        "model_ids": ["gpt-5.4", "gpt_5_4"],
                        "inference_profile": sample_profile("medium"),
                        "previous_profiles": [sample_profile("low")],
                    },
                    {
                        "creator_id": "anthropic",
                        "model_ids": ["claude-4.5"],
                        "inference_profile": sample_profile("medium"),
                    },
                    {
                        "creator_id": "anthropic",
                        "model_ids": ["claude-4-5"],
                        "inference_profile": sample_profile("high"),
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        // Exact lookup works even when spelling twins disagree.
        let exact_ant = table.resolve("anthropic", "claude-4.5").unwrap();
        assert_eq!(exact_ant.profile["reasoning"]["default_effort"], "medium");

        // Respelling resolves when all spelling twins share the identical profile.
        let twin_hit = table.resolve("openai", "gpt-5-4").unwrap();
        assert_eq!(twin_hit.profile["reasoning"]["default_effort"], "medium");

        // Respelling returns None when spelling twins disagree (ambiguity refusal).
        assert_eq!(table.resolve("anthropic", "claude_4_5"), None);

        // Unknown creator returns None.
        assert_eq!(table.resolve("google", "gpt-5.4"), None);
    }

    #[test]
    fn apply_model_defaults_upgrades_superseded_but_preserves_owner_overrides() {
        let table = ModelDefaultsTable::parse(
            &json!({
                "contract_version": "tofu.model-inference-defaults/v1",
                "groups": [{
                    "creator_id": "openai",
                    "model_ids": ["gpt-5.4"],
                    "inference_profile": sample_profile("high"),
                    "previous_profiles": [sample_profile("low")],
                }]
            })
            .to_string(),
        )
        .unwrap();

        // Empty model receives defaults and reports changed=true; second apply is idempotent (false).
        let mut fresh = json!({"creator_id": "openai", "model_id": "gpt-5.4"})
            .as_object()
            .unwrap()
            .clone();
        assert!(apply_model_defaults(&mut fresh, None, &table).unwrap());
        assert_eq!(
            fresh["inference_profile"]["reasoning"]["default_effort"],
            "high"
        );
        assert!(!apply_model_defaults(&mut fresh, None, &table).unwrap());

        // Superseded previous profile upgrades automatically to the new default.
        let mut legacy = json!({
            "creator_id": "openai",
            "model_id": "gpt-5.4",
            "inference_profile": sample_profile("low"),
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(apply_model_defaults(&mut legacy, None, &table).unwrap());
        assert_eq!(
            legacy["inference_profile"]["reasoning"]["default_effort"],
            "high"
        );

        // Owner custom edit (medium != previous low) is preserved intact.
        let mut custom = json!({
            "creator_id": "openai",
            "model_id": "gpt-5.4",
            "inference_profile": sample_profile("medium"),
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(!apply_model_defaults(&mut custom, None, &table).unwrap());
        assert_eq!(
            custom["inference_profile"]["reasoning"]["default_effort"],
            "medium"
        );

        // Baseline merges on top of table defaults when present.
        let mut with_baseline = json!({"creator_id": "openai", "model_id": "gpt-5.4"})
            .as_object()
            .unwrap()
            .clone();
        let baseline = json!({
            "inference_profile": {
                "sampling": {"min_temperature": 0.0, "max_temperature": 1.0, "temperature": 0.2}
            }
        });
        assert!(apply_model_defaults(&mut with_baseline, Some(&baseline), &table).unwrap());
        assert_eq!(
            with_baseline["inference_profile"]["reasoning"]["default_effort"],
            "high"
        );
        assert_eq!(
            with_baseline["inference_profile"]["sampling"]["temperature"],
            0.2
        );
    }

    #[test]
    fn unique_spelling_row_accepts_matching_facts_and_rejects_divergent_facts() {
        let rows = vec![
            json!({
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "capabilities": ["chat"],
                "context_window": 128_000,
                "display_name": "GPT 5.4",
            }),
            json!({
                "creator_id": "openai",
                "model_id": "gpt_5_4",
                "capabilities": ["chat"],
                "context_window": 128_000,
                "display_name": "Alias spelling",
            }),
            // Duplicate exact identity ignored (first seen wins).
            json!({
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "capabilities": ["vision"],
                "context_window": 999_999,
            }),
            // Divergent official facts for anthropic twins.
            json!({
                "creator_id": "anthropic",
                "model_id": "claude-4.5",
                "capabilities": ["chat"],
                "context_window": 200_000,
            }),
            json!({
                "creator_id": "anthropic",
                "model_id": "claude-4-5",
                "capabilities": ["chat"],
                "context_window": 1_000_000,
            }),
        ];
        let index = index_spelling_identities(&rows);

        let resolved = unique_spelling_row(&index, Some("openai"), "gpt-5-4").unwrap();
        assert_eq!(resolved["model_id"], "gpt-5.4");
        assert_eq!(resolved["context_window"], 128_000);

        // Conflicting official facts -> None.
        assert_eq!(
            unique_spelling_row(&index, Some("anthropic"), "claude_4_5"),
            None
        );
        // Empty/missing creator -> None.
        assert_eq!(unique_spelling_row(&index, None, "gpt-5.4"), None);
        assert_eq!(unique_spelling_row(&index, Some(""), "gpt-5.4"), None);
    }
}
