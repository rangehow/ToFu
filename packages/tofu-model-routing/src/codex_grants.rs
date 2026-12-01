//! Pure planning for Codex grant history, ported from
//! `lib/model_routing/codex_grant_history.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::json_util::as_plain_object;
use crate::rpc::RoutingError;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModelIdentity {
    pub creator_id: String,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub wire_id: String,
    pub model: Option<ModelIdentity>,
    pub reservable_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantHistory {
    pub complete: bool,
    pub wires: BTreeSet<String>,
    pub models: BTreeSet<ModelIdentity>,
    pub pending_wires: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantPlan {
    pub history: GrantHistory,
    pub grants: BTreeSet<ModelIdentity>,
}

pub fn plan_codex_grants(
    history: &GrantHistory,
    grants: &BTreeSet<ModelIdentity>,
    observations: &[Observation],
) -> Result<GrantPlan, RoutingError> {
    if !history.pending_wires.is_subset(&history.wires)
        || (!history.pending_wires.is_empty() && !history.complete)
    {
        return Err(RoutingError::value_error("invalid pending reservations"));
    }
    let mut wires: BTreeMap<String, BTreeSet<Option<ModelIdentity>>> = BTreeMap::new();
    let mut reservable: BTreeMap<String, bool> = BTreeMap::new();
    let mut models: BTreeMap<ModelIdentity, BTreeSet<String>> = BTreeMap::new();
    for obs in observations {
        if obs.wire_id.is_empty() {
            return Err(RoutingError::value_error("wire identity must be nonempty"));
        }
        if let Some(ref model) = obs.model {
            if model.creator_id.is_empty() || model.model_id.is_empty() {
                return Err(RoutingError::value_error("model identity must be complete"));
            }
            models
                .entry(model.clone())
                .or_default()
                .insert(obs.wire_id.clone());
        }
        wires
            .entry(obs.wire_id.clone())
            .or_default()
            .insert(obs.model.clone());
        let entry = reservable.entry(obs.wire_id.clone()).or_insert(true);
        *entry = *entry && obs.reservable_pending;
    }

    let mut result = grants.clone();
    let mut pending = history.pending_wires.clone();
    for (wire, identities) in &wires {
        if !history.complete {
            continue;
        }
        if identities.len() != 1 {
            pending.remove(wire);
            continue;
        }
        let identity = identities.iter().next().unwrap();
        let Some(model) = identity else {
            if !*reservable.get(wire).unwrap_or(&false) {
                pending.remove(wire);
            } else if !history.wires.contains(wire) {
                pending.insert(wire.clone());
            }
            continue;
        };
        let eligible = !history.wires.contains(wire) || pending.contains(wire);
        pending.remove(wire);
        if eligible
            && !history.models.contains(model)
            && models.get(model).is_some_and(|ws| ws.len() == 1)
        {
            result.insert(model.clone());
        }
    }

    let mut out_wires = history.wires.clone();
    out_wires.extend(wires.into_keys());
    let mut out_models = history.models.clone();
    out_models.extend(models.into_keys());
    Ok(GrantPlan {
        history: GrantHistory {
            complete: history.complete,
            wires: out_wires,
            models: out_models,
            pending_wires: pending,
        },
        grants: result,
    })
}

pub fn establish_codex_baseline(
    history: &GrantHistory,
    observations: &[Observation],
) -> Result<GrantHistory, RoutingError> {
    plan_codex_grants(history, &BTreeSet::new(), &[])?;
    let seed = GrantHistory {
        complete: false,
        wires: history.wires.clone(),
        models: history.models.clone(),
        pending_wires: BTreeSet::new(),
    };
    let observed = plan_codex_grants(&seed, &BTreeSet::new(), observations)?;
    Ok(GrantHistory {
        complete: true,
        wires: observed.history.wires,
        models: observed.history.models,
        pending_wires: BTreeSet::new(),
    })
}

pub fn parse_history_json(val: &Value) -> Result<GrantHistory, RoutingError> {
    let obj = as_plain_object(val)
        .ok_or_else(|| RoutingError::value_error("history must be an object"))?;
    let complete = obj
        .get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            RoutingError::value_error("history completeness must be an explicit boolean")
        })?;
    let parse_str_set = |key: &str| -> BTreeSet<String> {
        obj.get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut models = BTreeSet::new();
    if let Some(arr) = obj.get("models").and_then(Value::as_array) {
        for item in arr {
            if let Some(mobj) = as_plain_object(item) {
                models.insert(ModelIdentity {
                    creator_id: mobj
                        .get("creator_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    model_id: mobj
                        .get("model_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                });
            }
        }
    }
    Ok(GrantHistory {
        complete,
        wires: parse_str_set("wires"),
        models,
        pending_wires: parse_str_set("pending_wires"),
    })
}

pub fn parse_observations_json(val: &Value) -> Result<Vec<Observation>, RoutingError> {
    let arr = val
        .as_array()
        .ok_or_else(|| RoutingError::value_error("observations must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = as_plain_object(item)
            .ok_or_else(|| RoutingError::value_error("observation must be an object"))?;
        let Some(wire_id) = obj.get("wire_id").and_then(Value::as_str) else {
            return Err(RoutingError::value_error("wire identity must be nonempty"));
        };
        if wire_id.is_empty() {
            return Err(RoutingError::value_error("wire identity must be nonempty"));
        }
        let model = match obj.get("model") {
            None | Some(Value::Null) => None,
            Some(mval) => {
                let Some(mobj) = as_plain_object(mval) else {
                    return Err(RoutingError::value_error("model identity must be complete"));
                };
                let (Some(c), Some(m)) = (
                    mobj.get("creator_id").and_then(Value::as_str),
                    mobj.get("model_id").and_then(Value::as_str),
                ) else {
                    return Err(RoutingError::value_error("model identity must be complete"));
                };
                if c.is_empty() || m.is_empty() {
                    return Err(RoutingError::value_error("model identity must be complete"));
                }
                Some(ModelIdentity {
                    creator_id: c.to_owned(),
                    model_id: m.to_owned(),
                })
            }
        };
        let reservable_pending = obj
            .get("reservable_pending")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(Observation {
            wire_id: wire_id.to_owned(),
            model,
            reservable_pending,
        });
    }
    Ok(out)
}

pub fn history_to_json(h: &GrantHistory) -> Value {
    json!({
        "complete": h.complete,
        "wires": h.wires.iter().cloned().collect::<Vec<_>>(),
        "models": h.models.iter().map(|m| json!({"creator_id": m.creator_id, "model_id": m.model_id})).collect::<Vec<_>>(),
        "pending_wires": h.pending_wires.iter().cloned().collect::<Vec<_>>(),
    })
}
