//! Declared Model defaults, spelling-identity resolution, and application,
//! ported from `lib/model_routing/model_defaults.py`.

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
