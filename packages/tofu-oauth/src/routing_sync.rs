//! Model-routing v2 OAuth synchronization, Codex grant history runtime,
//! recreated-grant suppression, scoped account restriction, and managed OAuth
//! collection merge transforms.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::cloaking::{codex_tier_models, managed_specs_json, OAUTH_PROVIDERS, OAUTH_SENTINEL_KEY};
use crate::error::OAuthError;
use crate::json_util::py_str_or_empty;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn model_registration_ready(model: &Map<String, Value>) -> bool {
    match model.get("registration_state") {
        None => true,
        Some(v) => v.as_str() == Some("ready"),
    }
}

pub fn plan_codex_grants(
    history: &GrantHistory,
    grants: &BTreeSet<ModelIdentity>,
    observations: &[Observation],
) -> Result<GrantPlan, OAuthError> {
    if !history.pending_wires.is_subset(&history.wires)
        || (!history.pending_wires.is_empty() && !history.complete)
    {
        return Err(OAuthError::value_error("invalid pending reservations"));
    }
    let mut wires: BTreeMap<String, BTreeSet<Option<ModelIdentity>>> = BTreeMap::new();
    let mut reservable: BTreeMap<String, bool> = BTreeMap::new();
    let mut models: BTreeMap<ModelIdentity, BTreeSet<String>> = BTreeMap::new();
    for obs in observations {
        if obs.wire_id.is_empty() {
            return Err(OAuthError::value_error("wire identity must be nonempty"));
        }
        if let Some(ref model) = obs.model {
            if model.creator_id.is_empty() || model.model_id.is_empty() {
                return Err(OAuthError::value_error("model identity must be complete"));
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
) -> Result<GrantHistory, OAuthError> {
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

/// Port of `lib/oauth/codex_baseline.py:baseline_codex_history`.
pub fn baseline_codex_history(
    document: &Value,
    account_fingerprint: &str,
    catalog_rows: &Value,
    preserve_complete: bool,
) -> Result<Value, OAuthError> {
    if !is_hex64(account_fingerprint) {
        return Err(
            OAuthError::model_routing("Codex account identity is unavailable")
                .with_kind("codex_baseline_unavailable"),
        );
    }
    let Some(rows_arr) = catalog_rows.as_array() else {
        return Err(OAuthError::model_routing("Codex catalog is unavailable")
            .with_kind("codex_baseline_unavailable"));
    };
    if rows_arr.is_empty() {
        return Err(OAuthError::model_routing("Codex catalog is unavailable")
            .with_kind("codex_baseline_unavailable"));
    }
    let mut wires: Vec<String> = Vec::with_capacity(rows_arr.len());
    for row in rows_arr {
        let Some(wire) = row
            .as_object()
            .and_then(|o| o.get("slug"))
            .and_then(Value::as_str)
        else {
            return Err(OAuthError::model_routing("Codex catalog is invalid")
                .with_kind("codex_baseline_unavailable"));
        };
        if wire.trim().is_empty() || wire != wire.trim() {
            return Err(OAuthError::model_routing("Codex catalog is invalid")
                .with_kind("codex_baseline_unavailable"));
        }
        wires.push(wire.to_owned());
    }

    let mut doc = document
        .as_object()
        .cloned()
        .ok_or_else(|| OAuthError::type_error("document must be an object"))?;

    let accesses: HashSet<String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let credentials: Vec<(String, String)> = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| {
                    r.get("kind").and_then(Value::as_str) == Some("oauth")
                        && r.get("provider_access_id")
                            .and_then(Value::as_str)
                            .is_some_and(|aid| accesses.contains(aid))
                })
                .map(|r| {
                    (
                        py_str_or_empty(r.get("provider_access_id")),
                        py_str_or_empty(r.get("credential_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    if credentials.is_empty() {
        return Err(OAuthError::model_routing("Codex credential is unavailable")
            .with_kind("codex_baseline_unavailable"));
    }

    let offerings_all = doc
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let deployments_all = doc
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let revocations = doc
        .get("revocation_history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut histories: Vec<Value> = doc
        .get("codex_seen_history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for (access_id, credential_id) in credentials {
        let matching_indices: Vec<usize> = histories
            .iter()
            .enumerate()
            .filter_map(|(idx, h)| {
                let obj = h.as_object()?;
                if obj.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                    && obj.get("credential_id").and_then(Value::as_str)
                        == Some(credential_id.as_str())
                    && obj.get("account_fingerprint").and_then(Value::as_str)
                        == Some(account_fingerprint)
                {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();
        if matching_indices.len() > 1 {
            return Err(OAuthError::model_routing("duplicate Codex history")
                .with_kind("codex_baseline_unavailable"));
        }
        let existing_idx = matching_indices.first().copied();
        if preserve_complete {
            if let Some(idx) = existing_idx {
                if histories[idx]
                    .as_object()
                    .and_then(|o| o.get("complete"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    continue;
                }
            }
        }

        let mut seen = if let Some(idx) = existing_idx {
            let h = histories[idx].as_object().unwrap();
            let complete = h.get("complete").and_then(Value::as_bool).unwrap_or(false);
            let h_wires = h
                .get("wire_model_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let h_models = h
                .get("models")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_object)
                        .map(|m| ModelIdentity {
                            creator_id: py_str_or_empty(m.get("creator_id")),
                            model_id: py_str_or_empty(m.get("model_id")),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let h_pending = h
                .get("pending_wire_model_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            GrantHistory {
                complete,
                wires: h_wires,
                models: h_models,
                pending_wires: h_pending,
            }
        } else {
            GrantHistory {
                complete: false,
                wires: BTreeSet::new(),
                models: BTreeSet::new(),
                pending_wires: BTreeSet::new(),
            }
        };

        let mut observations: Vec<Observation> = wires
            .iter()
            .map(|w| Observation {
                wire_id: w.clone(),
                model: None,
                reservable_pending: false,
            })
            .collect();

        let offerings_map: HashMap<String, &Map<String, Value>> = offerings_all
            .iter()
            .filter_map(Value::as_object)
            .filter(|r| {
                r.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
            })
            .filter_map(|r| Some((r.get("offering_id")?.as_str()?.to_owned(), r)))
            .collect();

        for dep in deployments_all.iter().filter_map(Value::as_object) {
            let oid = py_str_or_empty(dep.get("offering_id"));
            let Some(offering) = offerings_map.get(&oid) else {
                continue;
            };
            let identity =
                offering
                    .get("model")
                    .and_then(Value::as_object)
                    .map(|m| ModelIdentity {
                        creator_id: py_str_or_empty(m.get("creator_id")),
                        model_id: py_str_or_empty(m.get("model_id")),
                    });
            observations.push(Observation {
                wire_id: py_str_or_empty(dep.get("wire_model_id")),
                model: identity,
                reservable_pending: false,
            });
        }

        for tomb in revocations.iter().filter_map(Value::as_object) {
            let identity = ModelIdentity {
                creator_id: py_str_or_empty(tomb.get("creator_id")),
                model_id: py_str_or_empty(tomb.get("model_id")),
            };
            seen.models.insert(identity.clone());
            if let Some(excl) = tomb
                .get("excluded_wire_model_ids")
                .and_then(Value::as_array)
            {
                for w in excl.iter().filter_map(Value::as_str) {
                    observations.push(Observation {
                        wire_id: w.to_owned(),
                        model: Some(identity.clone()),
                        reservable_pending: false,
                    });
                }
            }
        }

        let baseline = establish_codex_baseline(&seen, &observations)?;
        let new_entry = json!({
            "provider_access_id": access_id,
            "credential_id": credential_id,
            "account_fingerprint": account_fingerprint,
            "complete": true,
            "wire_model_ids": baseline.wires.into_iter().collect::<Vec<_>>(),
            "models": baseline.models.into_iter().map(|m| json!({
                "creator_id": m.creator_id,
                "model_id": m.model_id,
            })).collect::<Vec<_>>(),
            "pending_wire_model_ids": [],
        });
        if let Some(idx) = existing_idx {
            if let Some(obj) = histories[idx].as_object_mut() {
                for (k, v) in new_entry.as_object().unwrap() {
                    obj.insert(k.clone(), v.clone());
                }
            }
        } else {
            histories.push(new_entry);
        }
    }

    doc.insert("codex_seen_history".to_owned(), Value::Array(histories));
    Ok(Value::Object(doc))
}

pub fn has_complete_codex_history(document: &Value, fingerprint: &str) -> bool {
    document
        .as_object()
        .and_then(|d| d.get("codex_seen_history"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().filter_map(Value::as_object).any(|row| {
                row.get("complete").and_then(Value::as_bool) == Some(true)
                    && row.get("account_fingerprint").and_then(Value::as_str) == Some(fingerprint)
            })
        })
}

/// Port of `lib/oauth/codex_history_runtime.py:apply_codex_history`.
/// `wire_pending_eligible` maps wire_id -> bool for `(creator_family(wire) == 'openai' && strip_routing_decoration(wire) == wire)`.
pub fn apply_codex_history(
    previous: &Value,
    candidate: &Value,
    fingerprint: &str,
    evidence_wires: &BTreeSet<String>,
    visible_wires: &BTreeSet<String>,
    wire_pending_eligible: &HashMap<String, bool>,
) -> Result<Value, OAuthError> {
    let mut cand = candidate
        .as_object()
        .cloned()
        .ok_or_else(|| OAuthError::type_error("candidate must be an object"))?;

    let accesses: HashMap<String, Map<String, Value>> = cand
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .map(|r| (py_str_or_empty(r.get("provider_access_id")), r.clone()))
                .collect()
        })
        .unwrap_or_default();

    let prev_credentials: HashSet<(String, String)> = previous
        .as_object()
        .and_then(|d| d.get("credentials"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| {
                    (
                        py_str_or_empty(r.get("credential_id")),
                        py_str_or_empty(r.get("provider_access_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let all_offerings = cand
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let all_deployments = cand
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let enabled_connections: HashSet<String> = cand
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
                .map(|c| py_str_or_empty(c.get("connection_id")))
                .collect()
        })
        .unwrap_or_default();

    let mut models_by_id: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    if let Some(models) = cand.get("models").and_then(Value::as_array) {
        for m in models.iter().filter_map(Value::as_object) {
            models_by_id
                .entry(py_str_or_empty(m.get("model_id")))
                .or_default()
                .push(m.clone());
        }
    }

    let mut denied_models: HashSet<ModelIdentity> = HashSet::new();
    let mut denied_wires: HashSet<String> = HashSet::new();
    if let Some(revs) = cand.get("revocation_history").and_then(Value::as_array) {
        for row in revs.iter().filter_map(Value::as_object) {
            if row.get("model_revoked").and_then(Value::as_bool) == Some(true) {
                denied_models.insert(ModelIdentity {
                    creator_id: py_str_or_empty(row.get("creator_id")),
                    model_id: py_str_or_empty(row.get("model_id")),
                });
            }
            if let Some(excl) = row.get("excluded_wire_model_ids").and_then(Value::as_array) {
                for w in excl.iter().filter_map(Value::as_str) {
                    denied_wires.insert(w.to_owned());
                }
            }
        }
    }

    let mut credentials_arr = cand
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut histories_arr = cand
        .get("codex_seen_history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for history_val in histories_arr.iter_mut() {
        let Some(history) = history_val.as_object_mut() else {
            continue;
        };
        if history.get("complete").and_then(Value::as_bool) != Some(true)
            || history.get("account_fingerprint").and_then(Value::as_str) != Some(fingerprint)
        {
            continue;
        }
        let credential_id = py_str_or_empty(history.get("credential_id"));
        let access_id = py_str_or_empty(history.get("provider_access_id"));

        let cred_idx = credentials_arr.iter().position(|c| {
            c.as_object().is_some_and(|o| {
                o.get("credential_id").and_then(Value::as_str) == Some(credential_id.as_str())
                    && o.get("provider_access_id").and_then(Value::as_str)
                        == Some(access_id.as_str())
                    && o.get("kind").and_then(Value::as_str) == Some("oauth")
                    && accesses.contains_key(&access_id)
            })
        });
        let Some(cidx) = cred_idx else {
            history.insert(
                "pending_wire_model_ids".to_owned(),
                Value::Array(Vec::new()),
            );
            continue;
        };
        if !prev_credentials.contains(&(credential_id.clone(), access_id.clone())) {
            history.insert(
                "pending_wire_model_ids".to_owned(),
                Value::Array(Vec::new()),
            );
            continue;
        }

        let cred_obj = credentials_arr[cidx].as_object().unwrap().clone();
        let access_obj = accesses.get(&access_id).unwrap();
        let auth = cred_obj
            .get("authorization")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let mut grants: BTreeSet<ModelIdentity> = BTreeSet::new();
        if let Some(arr) = auth.get("models").and_then(Value::as_array) {
            for r in arr.iter().filter_map(Value::as_object) {
                grants.insert(ModelIdentity {
                    creator_id: py_str_or_empty(r.get("creator_id")),
                    model_id: py_str_or_empty(r.get("model_id")),
                });
            }
        }
        if let Some(scoped) = auth
            .get("codex_account_grants")
            .and_then(Value::as_object)
            .and_then(|m| m.get(fingerprint))
            .and_then(Value::as_array)
        {
            for r in scoped.iter().filter_map(Value::as_object) {
                grants.insert(ModelIdentity {
                    creator_id: py_str_or_empty(r.get("creator_id")),
                    model_id: py_str_or_empty(r.get("model_id")),
                });
            }
        }

        let reserved: BTreeSet<String> = history
            .get("pending_wire_model_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|w| evidence_wires.contains(*w))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        // Build observations & eligible map
        let offerings_map: HashMap<String, &Map<String, Value>> = all_offerings
            .iter()
            .filter_map(Value::as_object)
            .filter(|r| {
                r.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
            })
            .map(|r| (py_str_or_empty(r.get("offering_id")), r))
            .collect();
        let deployments_by_wire: HashMap<String, &Map<String, Value>> = all_deployments
            .iter()
            .filter_map(Value::as_object)
            .filter(|r| offerings_map.contains_key(&py_str_or_empty(r.get("offering_id"))))
            .map(|r| (py_str_or_empty(r.get("wire_model_id")), r))
            .collect();
        let cred_conns: HashSet<String> = auth
            .get("connection_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|c| enabled_connections.contains(*c))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let access_enabled = access_obj.get("enabled").and_then(Value::as_bool) == Some(true);
        let cred_enabled = cred_obj.get("enabled").and_then(Value::as_bool) == Some(true);

        let mut observations: Vec<Observation> = Vec::new();
        let mut eligible: BTreeMap<ModelIdentity, String> = BTreeMap::new();

        for wire in evidence_wires {
            let dep = deployments_by_wire.get(wire).copied();
            let offering = dep.and_then(|d| {
                offerings_map
                    .get(&py_str_or_empty(d.get("offering_id")))
                    .copied()
            });
            let exact = ModelIdentity {
                creator_id: "openai".to_owned(),
                model_id: wire.clone(),
            };
            let available = dep.is_some()
                && access_enabled
                && cred_enabled
                && offering
                    .and_then(|o| o.get("enabled"))
                    .and_then(Value::as_bool)
                    == Some(true)
                && offering
                    .and_then(|o| o.get("stale"))
                    .and_then(Value::as_bool)
                    != Some(true)
                && dep
                    .and_then(|d| d.get("connection_id"))
                    .and_then(Value::as_str)
                    .is_some_and(|cid| cred_conns.contains(cid))
                && visible_wires.contains(wire)
                && !denied_wires.contains(wire)
                && !denied_models.contains(&exact);
            let ref_id = offering
                .and_then(|o| o.get("model"))
                .and_then(Value::as_object)
                .map(|m| ModelIdentity {
                    creator_id: py_str_or_empty(m.get("creator_id")),
                    model_id: py_str_or_empty(m.get("model_id")),
                });
            let matches = models_by_id.get(wire).map(Vec::as_slice).unwrap_or(&[]);
            if ref_id.as_ref() == Some(&exact) && matches.len() == 1 {
                let has_issues = dep
                    .and_then(|d| d.get("registration_issues"))
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let ready = matches[0].get("registration_state").and_then(Value::as_str)
                    == Some("ready")
                    && dep
                        .and_then(|d| d.get("identity_confidence"))
                        .and_then(Value::as_str)
                        == Some("high")
                    && !has_issues;
                if ready && available {
                    eligible.insert(exact.clone(), wire.clone());
                }
                if !ready && available && reserved.contains(wire) {
                    observations.push(Observation {
                        wire_id: wire.clone(),
                        model: None,
                        reservable_pending: true,
                    });
                    continue;
                }
            }
            if ref_id.is_none() {
                let pending = available
                    && offering
                        .and_then(|o| o.get("pending_model_id"))
                        .and_then(Value::as_str)
                        == Some(wire.as_str())
                    && matches.is_empty()
                    && *wire_pending_eligible.get(wire).unwrap_or(&false);
                observations.push(Observation {
                    wire_id: wire.clone(),
                    model: None,
                    reservable_pending: pending,
                });
            } else {
                observations.push(Observation {
                    wire_id: wire.clone(),
                    model: ref_id,
                    reservable_pending: false,
                });
            }
        }

        let seen = GrantHistory {
            complete: true,
            wires: history
                .get("wire_model_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            models: history
                .get("models")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_object)
                        .map(|m| ModelIdentity {
                            creator_id: py_str_or_empty(m.get("creator_id")),
                            model_id: py_str_or_empty(m.get("model_id")),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            pending_wires: reserved,
        };

        let plan = plan_codex_grants(&seen, &grants, &observations)?;
        let new_grants: Vec<ModelIdentity> = plan.grants.difference(&grants).cloned().collect();
        if !new_grants.is_empty() {
            if let Some(auth_mut) = credentials_arr[cidx]
                .as_object_mut()
                .and_then(|o| o.get_mut("authorization"))
                .and_then(Value::as_object_mut)
            {
                let scoped_map = auth_mut
                    .entry("codex_account_grants".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .unwrap();
                let list = scoped_map
                    .entry(fingerprint.to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .unwrap();
                for model in new_grants {
                    if let Some(wire) = eligible.get(&model) {
                        list.push(json!({
                            "creator_id": model.creator_id,
                            "model_id": model.model_id,
                            "wire_model_id": wire,
                        }));
                    }
                }
            }
        }
        history.insert(
            "wire_model_ids".to_owned(),
            Value::Array(plan.history.wires.into_iter().map(Value::String).collect()),
        );
        history.insert(
            "models".to_owned(),
            Value::Array(
                plan.history
                    .models
                    .into_iter()
                    .map(|m| json!({"creator_id": m.creator_id, "model_id": m.model_id}))
                    .collect(),
            ),
        );
        history.insert(
            "pending_wire_model_ids".to_owned(),
            Value::Array(
                plan.history
                    .pending_wires
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }

    cand.insert("credentials".to_owned(), Value::Array(credentials_arr));
    cand.insert("codex_seen_history".to_owned(), Value::Array(histories_arr));
    Ok(Value::Object(cand))
}

/// Port of `lib/oauth/codex_recreated_grants.py:suppress_recreated_codex_grants`.
pub fn suppress_recreated_codex_grants(previous: &Value, candidate: &Value) -> Value {
    let Some(prev_obj) = previous.as_object() else {
        return candidate.clone();
    };
    let Some(mut cand) = candidate.as_object().cloned() else {
        return candidate.clone();
    };
    let mut history: HashMap<(String, String, String), &Map<String, Value>> = HashMap::new();
    if let Some(revs) = prev_obj.get("revocation_history").and_then(Value::as_array) {
        for row in revs.iter().filter_map(Value::as_object) {
            history.insert(
                (
                    py_str_or_empty(row.get("credential_id")),
                    py_str_or_empty(row.get("creator_id")),
                    py_str_or_empty(row.get("model_id")),
                ),
                row,
            );
        }
    }
    let old_ids: HashSet<String> = prev_obj
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| py_str_or_empty(r.get("credential_id")))
                .collect()
        })
        .unwrap_or_default();

    let access_ids: HashSet<String> = cand
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .map(|r| py_str_or_empty(r.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();

    let mut retained_baseline_keys: HashSet<(String, String)> = HashSet::new();
    if let Some(seen_hist) = cand
        .get_mut("codex_seen_history")
        .and_then(Value::as_array_mut)
    {
        for row in seen_hist.iter_mut().filter_map(Value::as_object_mut) {
            let cid = py_str_or_empty(row.get("credential_id"));
            let aid = py_str_or_empty(row.get("provider_access_id"));
            if !old_ids.contains(&cid) {
                retained_baseline_keys.insert((cid, aid));
            }
        }
    }

    let mut cleared_baselines: HashSet<(String, String)> = HashSet::new();
    if let Some(creds) = cand.get_mut("credentials").and_then(Value::as_array_mut) {
        for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
            let cid = py_str_or_empty(cred.get("credential_id"));
            let aid = py_str_or_empty(cred.get("provider_access_id"));
            if old_ids.contains(&cid) || !access_ids.contains(&aid) {
                continue;
            }
            let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut) else {
                continue;
            };
            if retained_baseline_keys.contains(&(cid.clone(), aid.clone())) {
                cleared_baselines.insert((cid, aid));
                auth.insert("models".to_owned(), Value::Array(Vec::new()));
                continue;
            }
            let Some(models) = auth.get("models").and_then(Value::as_array) else {
                continue;
            };
            let mut retained = Vec::new();
            for grant_val in models {
                let mut grant = grant_val.as_object().cloned().unwrap_or_default();
                let key = (
                    cid.clone(),
                    py_str_or_empty(grant.get("creator_id")),
                    py_str_or_empty(grant.get("model_id")),
                );
                if let Some(rec) = history.get(&key) {
                    if rec.get("model_revoked").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    let mut excluded: BTreeSet<String> = grant
                        .get("excluded_wire_model_ids")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(rec_excl) =
                        rec.get("excluded_wire_model_ids").and_then(Value::as_array)
                    {
                        for w in rec_excl.iter().filter_map(Value::as_str) {
                            excluded.insert(w.to_owned());
                        }
                    }
                    if !excluded.is_empty() {
                        grant.insert(
                            "excluded_wire_model_ids".to_owned(),
                            Value::Array(excluded.into_iter().map(Value::String).collect()),
                        );
                    }
                }
                retained.push(Value::Object(grant));
            }
            auth.insert("models".to_owned(), Value::Array(retained));
        }
    }

    if !cleared_baselines.is_empty() {
        if let Some(seen_hist) = cand
            .get_mut("codex_seen_history")
            .and_then(Value::as_array_mut)
        {
            for row in seen_hist.iter_mut().filter_map(Value::as_object_mut) {
                let key = (
                    py_str_or_empty(row.get("credential_id")),
                    py_str_or_empty(row.get("provider_access_id")),
                );
                if cleared_baselines.contains(&key) {
                    row.insert(
                        "pending_wire_model_ids".to_owned(),
                        Value::Array(Vec::new()),
                    );
                }
            }
        }
    }

    Value::Object(cand)
}

/// Port of `lib/oauth/scoped_catalog.py:restrict_to_observed_account`.
pub fn restrict_to_observed_account(
    candidate: &Value,
    imported: &Value,
    fingerprint: &str,
) -> Result<Value, OAuthError> {
    let mut cand = candidate
        .as_object()
        .cloned()
        .ok_or_else(|| OAuthError::type_error("candidate must be an object"))?;
    let imp = imported
        .as_object()
        .ok_or_else(|| OAuthError::type_error("imported must be an object"))?;

    let ids: HashSet<String> = imp
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| py_str_or_empty(r.get("credential_id")))
                .collect()
        })
        .unwrap_or_default();

    let offerings: HashMap<String, Option<Map<String, Value>>> = imp
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| {
                    (
                        py_str_or_empty(r.get("offering_id")),
                        r.get("model").and_then(Value::as_object).cloned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut wires: HashMap<(String, String), String> = HashMap::new();
    if let Some(deps) = imp.get("deployments").and_then(Value::as_array) {
        for row in deps.iter().filter_map(Value::as_object) {
            let oid = py_str_or_empty(row.get("offering_id"));
            if let Some(Some(model)) = offerings.get(&oid) {
                wires.insert(
                    (
                        py_str_or_empty(model.get("creator_id")),
                        py_str_or_empty(model.get("model_id")),
                    ),
                    py_str_or_empty(row.get("wire_model_id")),
                );
            }
        }
    }

    if let Some(creds) = cand.get_mut("credentials").and_then(Value::as_array_mut) {
        for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
            let cid = py_str_or_empty(cred.get("credential_id"));
            if !ids.contains(&cid) {
                continue;
            }
            let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut) else {
                continue;
            };
            let mut grants: Vec<Value> = Vec::new();
            if let Some(models) = auth.get("models").and_then(Value::as_array) {
                for mval in models {
                    if let Some(mobj) = mval.as_object() {
                        let key = (
                            py_str_or_empty(mobj.get("creator_id")),
                            py_str_or_empty(mobj.get("model_id")),
                        );
                        if let Some(wire) = wires.get(&key) {
                            let mut g = mobj.clone();
                            g.insert("wire_model_id".to_owned(), Value::String(wire.clone()));
                            grants.push(Value::Object(g));
                        }
                    }
                }
            }
            if grants.is_empty() {
                return Err(
                    OAuthError::model_routing("No maintained Codex supply was observed")
                        .with_kind("subscription_account_supply_unavailable"),
                );
            }
            auth.insert("models".to_owned(), Value::Array(Vec::new()));
            let mut scoped = Map::new();
            scoped.insert(fingerprint.to_owned(), Value::Array(grants));
            auth.insert("codex_account_grants".to_owned(), Value::Object(scoped));
        }
    }

    Ok(Value::Object(cand))
}

/// Port of `lib/oauth/outbound.py:_preserve_codex_offering_ids`.
pub fn preserve_codex_offering_ids(previous: &Value, incoming: &Value) -> Value {
    let Some(prev_obj) = previous.as_object() else {
        return incoming.clone();
    };
    let Some(mut inc_obj) = incoming.as_object().cloned() else {
        return incoming.clone();
    };
    let old_deployments: HashMap<String, &Map<String, Value>> = prev_obj
        .get("deployments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| (py_str_or_empty(r.get("deployment_id")), r))
                .collect()
        })
        .unwrap_or_default();
    let old_offerings: HashMap<String, &Map<String, Value>> = prev_obj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| (py_str_or_empty(r.get("offering_id")), r))
                .collect()
        })
        .unwrap_or_default();
    let new_offerings: HashMap<String, Map<String, Value>> = inc_obj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|r| (py_str_or_empty(r.get("offering_id")), r.clone()))
                .collect()
        })
        .unwrap_or_default();

    let mut rewrites: HashMap<String, String> = HashMap::new();
    if let Some(deps) = inc_obj.get("deployments").and_then(Value::as_array) {
        for dep in deps.iter().filter_map(Value::as_object) {
            let did = py_str_or_empty(dep.get("deployment_id"));
            let Some(prior) = old_deployments.get(&did) else {
                continue;
            };
            let old_oid = py_str_or_empty(prior.get("offering_id"));
            let new_oid = py_str_or_empty(dep.get("offering_id"));
            let (Some(old), Some(new)) = (old_offerings.get(&old_oid), new_offerings.get(&new_oid))
            else {
                continue;
            };
            let Some(ref_val) = new.get("model").filter(|v| v.is_object()) else {
                continue;
            };
            let ref_obj = ref_val.as_object().unwrap();
            let same_access = old.get("provider_access_id") == new.get("provider_access_id");
            let same_model = old.get("model") == Some(ref_val);
            let pending_match = old.get("pending_model_id").and_then(Value::as_str)
                == ref_obj.get("model_id").and_then(Value::as_str)
                && ref_obj.get("model_id").and_then(Value::as_str)
                    == dep.get("wire_model_id").and_then(Value::as_str)
                && ref_obj.get("creator_id").and_then(Value::as_str) == Some("openai");
            if same_access && (same_model || pending_match) {
                rewrites.insert(new_oid, old_oid);
            }
        }
    }
    if rewrites.is_empty() {
        return Value::Object(inc_obj);
    }
    if let Some(offs) = inc_obj.get_mut("offerings").and_then(Value::as_array_mut) {
        for off in offs.iter_mut().filter_map(Value::as_object_mut) {
            let oid = py_str_or_empty(off.get("offering_id"));
            if let Some(mapped) = rewrites.get(&oid) {
                off.insert("offering_id".to_owned(), Value::String(mapped.clone()));
            }
        }
    }
    if let Some(deps) = inc_obj.get_mut("deployments").and_then(Value::as_array_mut) {
        for dep in deps.iter_mut().filter_map(Value::as_object_mut) {
            let oid = py_str_or_empty(dep.get("offering_id"));
            if let Some(mapped) = rewrites.get(&oid) {
                dep.insert("offering_id".to_owned(), Value::String(mapped.clone()));
            }
        }
    }
    Value::Object(inc_obj)
}

/// Port of `lib/oauth/outbound.py:_default_grant_new_codex_supply`.
pub fn default_grant_new_codex_supply(
    previous: &Value,
    candidate: &Value,
    fingerprint: &str,
    evidence_wires: &HashSet<String>,
    visible_wires: &HashSet<String>,
) -> Value {
    if !is_hex64(fingerprint) {
        return candidate.clone();
    }
    let Some(prev_obj) = previous.as_object() else {
        return candidate.clone();
    };
    let Some(mut cand) = candidate.as_object().cloned() else {
        return candidate.clone();
    };
    let accesses: HashSet<String> = cand
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
                .map(|r| py_str_or_empty(r.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();

    let mut seen_models: HashSet<(String, String)> = HashSet::new();
    let mut seen_wires: HashSet<String> = HashSet::new();
    if let Some(hists) = prev_obj.get("codex_seen_history").and_then(Value::as_array) {
        for h in hists.iter().filter_map(Value::as_object) {
            if let Some(ms) = h.get("models").and_then(Value::as_array) {
                for m in ms.iter().filter_map(Value::as_object) {
                    seen_models.insert((
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    ));
                }
            }
            if let Some(ws) = h.get("wire_model_ids").and_then(Value::as_array) {
                for w in ws.iter().filter_map(Value::as_str) {
                    seen_wires.insert(w.to_owned());
                }
            }
        }
    }

    let mut denied_models: HashSet<(String, String)> = HashSet::new();
    let mut denied_wires: HashSet<String> = HashSet::new();
    if let Some(revs) = prev_obj.get("revocation_history").and_then(Value::as_array) {
        for r in revs.iter().filter_map(Value::as_object) {
            if r.get("model_revoked").and_then(Value::as_bool) == Some(true) {
                denied_models.insert((
                    py_str_or_empty(r.get("creator_id")),
                    py_str_or_empty(r.get("model_id")),
                ));
            }
            if let Some(ws) = r.get("excluded_wire_model_ids").and_then(Value::as_array) {
                for w in ws.iter().filter_map(Value::as_str) {
                    denied_wires.insert(w.to_owned());
                }
            }
        }
    }

    let mut disabled_models: HashSet<(String, String)> = HashSet::new();
    if let Some(offs) = prev_obj.get("offerings").and_then(Value::as_array) {
        for o in offs.iter().filter_map(Value::as_object) {
            if !accesses.contains(&py_str_or_empty(o.get("provider_access_id"))) {
                continue;
            }
            if o.get("enabled").and_then(Value::as_bool) == Some(false) {
                if let Some(m) = o.get("model").and_then(Value::as_object) {
                    disabled_models.insert((
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    ));
                }
            }
        }
    }

    let mut previously_granted: HashSet<(String, String)> = HashSet::new();
    if let Some(creds) = prev_obj.get("credentials").and_then(Value::as_array) {
        for c in creds.iter().filter_map(Value::as_object) {
            if !accesses.contains(&py_str_or_empty(c.get("provider_access_id"))) {
                continue;
            }
            if let Some(auth) = c.get("authorization").and_then(Value::as_object) {
                if let Some(ms) = auth.get("models").and_then(Value::as_array) {
                    for g in ms.iter().filter_map(Value::as_object) {
                        previously_granted.insert((
                            py_str_or_empty(g.get("creator_id")),
                            py_str_or_empty(g.get("model_id")),
                        ));
                    }
                }
                if let Some(cag) = auth.get("codex_account_grants").and_then(Value::as_object) {
                    for list in cag.values().filter_map(Value::as_array) {
                        for g in list.iter().filter_map(Value::as_object) {
                            previously_granted.insert((
                                py_str_or_empty(g.get("creator_id")),
                                py_str_or_empty(g.get("model_id")),
                            ));
                        }
                    }
                }
            }
        }
    }

    let ready_models: HashSet<(String, String)> = cand
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|m| model_registration_ready(m))
                .map(|m| {
                    (
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let offerings: HashMap<String, Map<String, Value>> = cand
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| accesses.contains(&py_str_or_empty(r.get("provider_access_id"))))
                .map(|r| (py_str_or_empty(r.get("offering_id")), r.clone()))
                .collect()
        })
        .unwrap_or_default();

    let connections: HashSet<String> = cand
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("enabled").and_then(Value::as_bool) == Some(true))
                .map(|r| py_str_or_empty(r.get("connection_id")))
                .collect()
        })
        .unwrap_or_default();

    let deployments = cand
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut exact_counts: HashMap<((String, String), String), usize> = HashMap::new();
    for dep in deployments.iter().filter_map(Value::as_object) {
        let wire = py_str_or_empty(dep.get("wire_model_id"));
        let oid = py_str_or_empty(dep.get("offering_id"));
        if let Some(m) = offerings
            .get(&oid)
            .and_then(|o| o.get("model"))
            .and_then(Value::as_object)
        {
            let key = (
                py_str_or_empty(m.get("creator_id")),
                py_str_or_empty(m.get("model_id")),
            );
            *exact_counts.entry((key, wire)).or_insert(0) += 1;
        }
    }

    let Some(creds_mut) = cand.get_mut("credentials").and_then(Value::as_array_mut) else {
        return Value::Object(cand);
    };

    for dep in deployments.iter().filter_map(Value::as_object) {
        if dep
            .get("registration_issues")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            continue;
        }
        let oid = py_str_or_empty(dep.get("offering_id"));
        let Some(off) = offerings.get(&oid) else {
            continue;
        };
        let Some(m) = off.get("model").and_then(Value::as_object) else {
            continue;
        };
        let key = (
            py_str_or_empty(m.get("creator_id")),
            py_str_or_empty(m.get("model_id")),
        );
        let wire = py_str_or_empty(dep.get("wire_model_id"));
        let conn_id = py_str_or_empty(dep.get("connection_id"));
        let has_caps = off
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if off.get("enabled").and_then(Value::as_bool) != Some(true)
            || off.get("stale").and_then(Value::as_bool) == Some(true)
            || off.get("identity_state").and_then(Value::as_str) != Some("confirmed")
            || !has_caps
            || !ready_models.contains(&key)
            || wire != key.1
            || disabled_models.contains(&key)
            || seen_models.contains(&key)
            || denied_models.contains(&key)
            || previously_granted.contains(&key)
            || !visible_wires.contains(&wire)
            || !evidence_wires.contains(&wire)
            || seen_wires.contains(&wire)
            || denied_wires.contains(&wire)
            || !connections.contains(&conn_id)
            || exact_counts.get(&(key.clone(), wire.clone())).copied() != Some(1)
        {
            continue;
        }
        let off_access = py_str_or_empty(off.get("provider_access_id"));
        for cred in creds_mut.iter_mut().filter_map(Value::as_object_mut) {
            if py_str_or_empty(cred.get("provider_access_id")) != off_access
                || cred.get("enabled").and_then(Value::as_bool) != Some(true)
                || cred.get("kind").and_then(Value::as_str) != Some("oauth")
            {
                continue;
            }
            let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut) else {
                continue;
            };
            let has_conn = auth
                .get("connection_ids")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|c| c.as_str() == Some(conn_id.as_str())));
            if !has_conn {
                continue;
            }
            let already_in_models = auth
                .get("models")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter().filter_map(Value::as_object).any(|g| {
                        py_str_or_empty(g.get("creator_id")) == key.0
                            && py_str_or_empty(g.get("model_id")) == key.1
                    })
                });
            if already_in_models {
                continue;
            }
            let scoped_map = auth
                .entry("codex_account_grants".to_owned())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .unwrap();
            let list = scoped_map
                .entry(fingerprint.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap();
            let already_scoped = list.iter().filter_map(Value::as_object).any(|g| {
                py_str_or_empty(g.get("creator_id")) == key.0
                    && py_str_or_empty(g.get("model_id")) == key.1
                    && py_str_or_empty(g.get("wire_model_id")) == wire
            });
            if !already_scoped {
                list.push(json!({
                    "creator_id": key.0,
                    "model_id": key.1,
                    "wire_model_id": wire,
                }));
            }
        }
    }

    Value::Object(cand)
}

/// Port of `lib/oauth/outbound.py:_default_grant_new_subscription_supply` (given already-admitted document).
pub fn default_grant_new_subscription_supply(
    previous: &Value,
    candidate: &Value,
    admitted: &Value,
    plan_document: &Value,
    entry_id: &str,
) -> Value {
    let Some(prev_obj) = previous.as_object() else {
        return candidate.clone();
    };
    let Some(mut cand) = candidate.as_object().cloned() else {
        return candidate.clone();
    };
    let Some(adm) = admitted.as_object() else {
        return candidate.clone();
    };
    let Some(plan) = plan_document.as_object() else {
        return candidate.clone();
    };

    let ready_models: HashSet<(String, String)> = adm
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|m| model_registration_ready(m))
                .map(|m| {
                    (
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let accesses: HashSet<String> = cand
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(entry_id))
                .map(|r| py_str_or_empty(r.get("provider_access_id")))
                .collect()
        })
        .unwrap_or_default();

    let denied_models: HashSet<(String, String)> = prev_obj
        .get("revocation_history")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("model_revoked").and_then(Value::as_bool) == Some(true))
                .map(|r| {
                    (
                        py_str_or_empty(r.get("creator_id")),
                        py_str_or_empty(r.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut disabled_models: HashSet<(String, String)> = HashSet::new();
    if let Some(offs) = prev_obj.get("offerings").and_then(Value::as_array) {
        for o in offs.iter().filter_map(Value::as_object) {
            if !accesses.contains(&py_str_or_empty(o.get("provider_access_id"))) {
                continue;
            }
            if o.get("enabled").and_then(Value::as_bool) == Some(false) {
                if let Some(m) = o.get("model").and_then(Value::as_object) {
                    disabled_models.insert((
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    ));
                }
            }
        }
    }

    let mut previously_granted: HashSet<(String, String)> = HashSet::new();
    if let Some(creds) = prev_obj.get("credentials").and_then(Value::as_array) {
        for c in creds.iter().filter_map(Value::as_object) {
            if !accesses.contains(&py_str_or_empty(c.get("provider_access_id"))) {
                continue;
            }
            if let Some(models) = c
                .get("authorization")
                .and_then(Value::as_object)
                .and_then(|a| a.get("models"))
                .and_then(Value::as_array)
            {
                for g in models.iter().filter_map(Value::as_object) {
                    previously_granted.insert((
                        py_str_or_empty(g.get("creator_id")),
                        py_str_or_empty(g.get("model_id")),
                    ));
                }
            }
        }
    }

    let complete_deployments: HashSet<String> = adm
        .get("deployments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|d| {
                    !d.get("registration_issues")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                })
                .map(|d| py_str_or_empty(d.get("offering_id")))
                .collect()
        })
        .unwrap_or_default();

    let eligible_models: HashSet<(String, String)> = adm
        .get("offerings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| {
                    accesses.contains(&py_str_or_empty(r.get("provider_access_id")))
                        && r.get("enabled").and_then(Value::as_bool) == Some(true)
                        && r.get("stale").and_then(Value::as_bool) != Some(true)
                        && r.get("identity_state").and_then(Value::as_str) == Some("confirmed")
                        && complete_deployments.contains(&py_str_or_empty(r.get("offering_id")))
                })
                .filter_map(|r| r.get("model").and_then(Value::as_object))
                .map(|m| {
                    (
                        py_str_or_empty(m.get("creator_id")),
                        py_str_or_empty(m.get("model_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let Some(creds_mut) = cand.get_mut("credentials").and_then(Value::as_array_mut) else {
        return Value::Object(cand);
    };

    if let Some(plan_creds) = plan.get("credentials").and_then(Value::as_array) {
        for incoming in plan_creds.iter().filter_map(Value::as_object) {
            let cid = py_str_or_empty(incoming.get("credential_id"));
            let Some(cred) = creds_mut
                .iter_mut()
                .filter_map(Value::as_object_mut)
                .find(|c| {
                    py_str_or_empty(c.get("credential_id")) == cid
                        && accesses.contains(&py_str_or_empty(c.get("provider_access_id")))
                })
            else {
                continue;
            };
            if cred.get("enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut) else {
                continue;
            };
            let models_arr = auth
                .entry("models".to_owned())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap();
            let mut held: HashSet<(String, String)> = models_arr
                .iter()
                .filter_map(Value::as_object)
                .map(|g| {
                    (
                        py_str_or_empty(g.get("creator_id")),
                        py_str_or_empty(g.get("model_id")),
                    )
                })
                .collect();
            if let Some(inc_models) = incoming
                .get("authorization")
                .and_then(Value::as_object)
                .and_then(|a| a.get("models"))
                .and_then(Value::as_array)
            {
                for grant in inc_models {
                    let Some(gobj) = grant.as_object() else {
                        continue;
                    };
                    let key = (
                        py_str_or_empty(gobj.get("creator_id")),
                        py_str_or_empty(gobj.get("model_id")),
                    );
                    if held.contains(&key)
                        || !ready_models.contains(&key)
                        || disabled_models.contains(&key)
                        || denied_models.contains(&key)
                        || previously_granted.contains(&key)
                        || !eligible_models.contains(&key)
                    {
                        continue;
                    }
                    models_arr.push(grant.clone());
                    held.insert(key);
                }
            }
        }
    }

    Value::Object(cand)
}

/// Port of the collection merge & owner-control preservation loop inside
/// `lib/oauth/outbound.py:_upsert_oauth_provider`.
pub fn merge_managed_oauth_collections(
    current_document: &Value,
    plan_document: &Value,
    candidate: &Value,
    entry_id: &str,
    entry_oauth: &str,
    managed_tier_tags: &HashSet<String>,
) -> Value {
    let Some(cur_obj) = current_document.as_object() else {
        return candidate.clone();
    };
    let Some(plan_obj) = plan_document.as_object() else {
        return candidate.clone();
    };
    let Some(mut cand) = candidate.as_object().cloned() else {
        return candidate.clone();
    };

    let controls: &[(&str, &str, &[&str])] = &[
        ("providers", "provider_id", &["name"]),
        (
            "provider_accesses",
            "provider_access_id",
            &["enabled", "display_name", "quota_policy"],
        ),
        (
            "connections",
            "connection_id",
            &["enabled", "priority", "extra_headers"],
        ),
        (
            "credentials",
            "credential_id",
            &["enabled", "authorization", "quota_policy"],
        ),
        (
            "offerings",
            "offering_id",
            &["enabled", "priority", "actual_pricing"],
        ),
        ("deployments", "deployment_id", &["priority"]),
    ];

    for &(collection, id_field, fields) in controls {
        let previous: HashMap<String, &Map<String, Value>> = cur_obj
            .get(collection)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|r| (py_str_or_empty(r.get(id_field)), r))
                    .collect()
            })
            .unwrap_or_default();

        let Some(incoming_arr) = plan_obj.get(collection).and_then(Value::as_array) else {
            continue;
        };
        let target_arr = cand
            .entry(collection.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .unwrap();

        for inc_val in incoming_arr {
            let Some(incoming) = inc_val.as_object() else {
                continue;
            };
            let mut row = incoming.clone();
            let row_id = py_str_or_empty(row.get(id_field));
            let old = previous.get(&row_id).copied();

            if let Some(old_obj) = old {
                for &field in fields {
                    if let Some(val) = old_obj.get(field) {
                        row.insert(field.to_owned(), val.clone());
                    }
                }
                if collection == "offerings" && old_obj.contains_key("inherited_model_fields") {
                    for field in ["inherited_model_fields", "capabilities", "context_window"] {
                        if let Some(val) = old_obj.get(field) {
                            row.insert(field.to_owned(), val.clone());
                        }
                    }
                }
            }

            if collection == "offerings" && entry_oauth == "codex" && entry_id == "oauth_codex" {
                let catalog_window = incoming.get("context_window").cloned();
                let inherited: Vec<String> = old
                    .and_then(|o| o.get("inherited_model_fields"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let baseline_window = old.and_then(|o| o.get("catalog_context_window")).cloned();
                let catalog_inherits_context = incoming
                    .get("inherited_model_fields")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("context_window")));
                let old_has_inherited_ctx = inherited.iter().any(|f| f == "context_window");

                if old_has_inherited_ctx && catalog_inherits_context {
                    row.remove("catalog_context_window");
                } else if !catalog_inherits_context
                    && catalog_window.as_ref().is_some_and(|v| !v.is_null())
                    && (old.is_none()
                        || old.and_then(|o| o.get("context_window")) == catalog_window.as_ref()
                        || old_has_inherited_ctx
                        || (baseline_window.as_ref().is_some_and(|v| !v.is_null())
                            && old.and_then(|o| o.get("context_window"))
                                == baseline_window.as_ref()))
                {
                    let filtered_inherited: Vec<Value> = row
                        .get("inherited_model_fields")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|v| v.as_str() != Some("context_window"))
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    row.insert(
                        "inherited_model_fields".to_owned(),
                        Value::Array(filtered_inherited),
                    );
                    let cw = catalog_window.unwrap();
                    row.insert("context_window".to_owned(), cw.clone());
                    row.insert("catalog_context_window".to_owned(), cw);
                } else if let Some(bw) = baseline_window.filter(|v| !v.is_null()) {
                    row.insert("catalog_context_window".to_owned(), bw);
                }

                if inherited.iter().any(|f| f == "capabilities") {
                    row.remove("catalog_capabilities");
                } else if let Some(catalog_caps) = incoming.get("capabilities").cloned() {
                    let baseline = old.and_then(|o| o.get("catalog_capabilities"));
                    let old_caps_set: HashSet<&str> = old
                        .and_then(|o| o.get("capabilities"))
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let baseline_set: Option<HashSet<&str>> = baseline
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect());
                    if baseline_set.as_ref() == Some(&old_caps_set)
                        && baseline.is_some_and(|b| !b.is_null())
                    {
                        row.insert("capabilities".to_owned(), catalog_caps.clone());
                        row.insert("catalog_capabilities".to_owned(), catalog_caps);
                    } else if old.is_none()
                        || old.and_then(|o| o.get("capabilities")) == Some(&catalog_caps)
                    {
                        row.insert("catalog_capabilities".to_owned(), catalog_caps);
                    } else {
                        row.remove("catalog_capabilities");
                    }
                }
            }

            if collection == "offerings"
                && old
                    .and_then(|o| o.get("identity_state"))
                    .and_then(Value::as_str)
                    == Some("pending_identity")
                && row.get("model").is_some_and(|v| v.is_object())
                && entry_id == "oauth_codex"
            {
                if let (Some(rcw), Some(icw)) = (
                    row.get("context_window").and_then(Value::as_i64),
                    incoming.get("context_window").and_then(Value::as_i64),
                ) {
                    row.insert("context_window".to_owned(), Value::from(rcw.min(icw)));
                }
                let row_caps: BTreeSet<String> = row
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut allowed: HashSet<String> = incoming
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                allowed.extend(managed_tier_tags.iter().cloned());
                let capped: Vec<Value> = row_caps
                    .into_iter()
                    .filter(|c| allowed.contains(c))
                    .map(Value::String)
                    .collect();
                row.insert("capabilities".to_owned(), Value::Array(capped));
            }

            if let Some(profile) = old
                .and_then(|o| o.get("inference_profile"))
                .and_then(Value::as_object)
            {
                let src = profile.get("source").and_then(Value::as_str).unwrap_or("");
                if src != "provider_catalog" && src != "catalog" {
                    row.insert(
                        "inference_profile".to_owned(),
                        Value::Object(profile.clone()),
                    );
                }
            }
            target_arr.push(Value::Object(row));
        }
    }

    Value::Object(cand)
}

/// Extract active managed OAuth offerings and sorted model IDs for a provider.
pub fn managed_oauth_status_projection(provider_id: &str, document: &Value) -> Value {
    let Some(doc) = document.as_object() else {
        return json!({"offering_ids": [], "model_ids": []});
    };
    let access_ids: HashSet<&str> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| {
                    r.get("provider_id").and_then(Value::as_str) == Some(provider_id)
                        && r.get("enabled").and_then(Value::as_bool) == Some(true)
                })
                .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut offering_ids: Vec<String> = Vec::new();
    let mut models: BTreeSet<String> = BTreeSet::new();
    if let Some(offs) = doc.get("offerings").and_then(Value::as_array) {
        for row in offs.iter().filter_map(Value::as_object) {
            let aid = row
                .get("provider_access_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !access_ids.contains(aid) {
                continue;
            }
            offering_ids.push(py_str_or_empty(row.get("offering_id")));
            let mid = row
                .get("model")
                .and_then(Value::as_object)
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    row.get("pending_model_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                });
            if let Some(m) = mid {
                models.insert(m.to_owned());
            }
        }
    }
    json!({
        "offering_ids": offering_ids,
        "model_ids": models.into_iter().collect::<Vec<_>>(),
    })
}

/// Build the managed OAuth provider projection (`lib/oauth/outbound._managed_oauth_entry`).
pub fn build_managed_oauth_entry(
    provider: &str,
    plan_type: &str,
    observed_models: Option<&[Value]>,
    has_observed_models: bool,
    baseline: &[Value],
    template_recipes: &[Value],
) -> Value {
    let specs = managed_specs_json();
    let Some(spec) = specs.get(provider).and_then(Value::as_object) else {
        return json!({});
    };

    let (models, catalog_source): (Vec<Value>, &str) = if provider == "codex" {
        if let Some(obs) = observed_models {
            if !obs.is_empty() {
                (obs.to_vec(), "remote_cache")
            } else if !baseline.is_empty() {
                (baseline.to_vec(), "remote_cache")
            } else {
                (
                    codex_tier_models(plan_type)
                        .into_iter()
                        .map(|mid| {
                            json!({
                                "model_id": mid,
                                "capabilities": ["text", "vision"],
                                "catalog_visibility": if mid == "codex-auto-review" { "hide" } else { "list" },
                            })
                        })
                        .collect(),
                    "static_fallback",
                )
            }
        } else if !baseline.is_empty() {
            (baseline.to_vec(), "remote_cache")
        } else {
            (
                codex_tier_models(plan_type)
                    .into_iter()
                    .map(|mid| {
                        json!({
                            "model_id": mid,
                            "capabilities": ["text", "vision"],
                            "catalog_visibility": if mid == "codex-auto-review" { "hide" } else { "list" },
                        })
                    })
                    .collect(),
                "static_fallback",
            )
        }
    } else if provider == "kimi" {
        let chosen = if !baseline.is_empty() {
            baseline.to_vec()
        } else {
            template_recipes.to_vec()
        };
        (chosen, "template")
    } else {
        let chosen = if !baseline.is_empty() {
            baseline.to_vec()
        } else {
            spec.get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        (chosen, "static")
    };

    let stream_only = spec
        .get("stream_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let shaped_models: Vec<Value> = models
        .into_iter()
        .map(|m| {
            let mut obj = m.as_object().cloned().unwrap_or_default();
            obj.insert("stream_only".to_owned(), Value::Bool(stream_only));
            Value::Object(obj)
        })
        .collect();

    let mut out = Map::new();
    out.insert(
        "id".to_owned(),
        spec.get("id").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "name".to_owned(),
        spec.get("name").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "base_url".to_owned(),
        spec.get("base_url").cloned().unwrap_or(json!("")),
    );
    out.insert("brand".to_owned(), json!("oauth"));
    out.insert("enabled".to_owned(), Value::Bool(true));
    out.insert("oauth".to_owned(), Value::String(provider.to_owned()));
    out.insert("api_keys".to_owned(), json!([OAUTH_SENTINEL_KEY]));
    out.insert(
        "protocol".to_owned(),
        spec.get("protocol").cloned().unwrap_or(json!("")),
    );
    if provider == "codex" && has_observed_models {
        out.insert("responses_profile".to_owned(), json!("codex"));
    }
    out.insert(
        "thinking_format".to_owned(),
        spec.get("thinking_format").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "catalog_source".to_owned(),
        Value::String(catalog_source.to_owned()),
    );
    out.insert("models".to_owned(), Value::Array(shaped_models));
    Value::Object(out)
}

/// Evaluate skip guards and official directory missing model IDs for `_upsert_oauth_provider`.
pub fn evaluate_oauth_upsert_preconditions(
    document: &Value,
    entry: &Value,
    has_scoped_fingerprint: bool,
) -> Value {
    let entry_id = entry.get("id").and_then(Value::as_str).unwrap_or("");
    let catalog_source = entry
        .get("catalog_source")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_codex_accounts = document
        .get("subscription_accounts")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|r| r.get("provider").and_then(Value::as_str) == Some("codex"))
        });
    if !has_scoped_fingerprint && entry_id == "oauth_codex" && has_codex_accounts {
        return json!({"skip": true});
    }
    let has_codex_access = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|r| r.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
        });
    if entry_id == "oauth_codex" && catalog_source == "static_fallback" && has_codex_access {
        return json!({"skip": true});
    }

    let lookup = if entry_id == "oauth_kimi" {
        Some(("kimi", "moonshot"))
    } else if entry_id == "oauth_codex" && catalog_source == "remote_cache" {
        Some(("openai", "openai"))
    } else {
        None
    };

    if let Some((template_key, creator_id)) = lookup {
        let known: HashSet<&str> = document
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|r| r.get("creator_id").and_then(Value::as_str) == Some(creator_id))
                    .filter_map(|r| r.get("model_id").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let missing: Vec<String> = entry
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("model_id").and_then(Value::as_str))
                    .filter(|mid| !known.contains(mid))
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default();
        if !missing.is_empty() {
            return json!({
                "skip": false,
                "template_key": template_key,
                "creator_id": creator_id,
                "missing_ids": missing,
            });
        }
    }
    json!({"skip": false, "template_key": Value::Null, "creator_id": "", "missing_ids": []})
}

/// Plan provision/deprovision steps for `reconcile_oauth_providers`.
pub fn plan_reconcile_oauth_providers(tokens: &Map<String, Value>) -> Value {
    let mut desired: Vec<String> = Vec::new();
    let mut actions: Vec<Value> = Vec::new();
    for &provider in OAUTH_PROVIDERS {
        let tok = tokens.get(provider).and_then(Value::as_object);
        let has_access = tok
            .and_then(|t| t.get("access_token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_access {
            desired.push(provider.to_owned());
            let plan_type = tok
                .and_then(|t| t.get("plan_type"))
                .cloned()
                .unwrap_or(Value::Null);
            actions.push(json!({"provider": provider, "op": "provision", "plan_type": plan_type}));
        } else if provider == "codex"
            && tok
                .and_then(|t| t.get("codex_shared_reference"))
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        {
            actions.push(json!({"provider": provider, "op": "skip"}));
        } else {
            actions.push(json!({"provider": provider, "op": "deprovision"}));
        }
    }
    desired.sort();
    json!({"desired": desired, "actions": actions})
}

/// Fallback status map when model-routing repository is unavailable.
pub fn unavailable_oauth_statuses(providers: &[String]) -> Value {
    let specs = managed_specs_json();
    let mut out = Map::new();
    for provider in providers {
        let pid = specs
            .get(provider)
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        out.insert(
            provider.clone(),
            json!({
                "provider_ready": false,
                "provider_id": pid,
                "model_ids": [],
                "model_count": 0,
            }),
        );
    }
    Value::Object(out)
}

/// Disable future automatic Codex registrations across all seen-history rows.
pub fn disable_codex_seen_history(document: &Value) -> Value {
    let mut doc = document.clone();
    let mut changed = false;
    if let Some(arr) = doc
        .as_object_mut()
        .and_then(|d| d.get_mut("codex_seen_history"))
        .and_then(Value::as_array_mut)
    {
        for row in arr.iter_mut().filter_map(Value::as_object_mut) {
            let was_complete = row.get("complete") != Some(&Value::Bool(false));
            let had_pending = row
                .get("pending_wire_model_ids")
                .and_then(Value::as_array)
                .is_none_or(|a| !a.is_empty());
            if was_complete || had_pending {
                changed = true;
            }
            row.insert("complete".to_owned(), Value::Bool(false));
            row.insert("pending_wire_model_ids".to_owned(), json!([]));
        }
    }
    json!({"document": doc, "changed": changed})
}

/// Filter fetched Codex catalog rows to slugs in `maintained & visible_wires`.
pub fn filter_maintained_codex_rows(
    rows: &[Value],
    maintained: &HashSet<String>,
    visible_wires: &HashSet<String>,
) -> Vec<Value> {
    rows.iter()
        .filter(|r| {
            r.get("slug")
                .and_then(Value::as_str)
                .is_some_and(|s| maintained.contains(s) && visible_wires.contains(s))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_codex_history_records_wires_and_tombstones() {
        let doc = json!({
            "provider_accesses": [{"provider_access_id": "acc1", "provider_id": "oauth_codex"}],
            "credentials": [{"credential_id": "c1", "provider_access_id": "acc1", "kind": "oauth"}],
            "offerings": [],
            "deployments": [],
            "revocation_history": [
                {"creator_id": "openai", "model_id": "gpt-old", "excluded_wire_model_ids": ["gpt-old"]}
            ]
        });
        let fp = "a".repeat(64);
        let updated =
            baseline_codex_history(&doc, &fp, &json!([{"slug": "gpt-5.5"}]), false).unwrap();
        let h = &updated["codex_seen_history"][0];
        assert_eq!(h["complete"], true);
        assert_eq!(h["wire_model_ids"], json!(["gpt-5.5", "gpt-old"]));
    }

    #[test]
    fn suppress_recreated_codex_grants_respects_revocations() {
        let prev = json!({
            "credentials": [],
            "revocation_history": [
                {"credential_id": "c1", "creator_id": "openai", "model_id": "revoked", "model_revoked": true, "excluded_wire_model_ids": []},
                {"credential_id": "c1", "creator_id": "openai", "model_id": "partial", "model_revoked": false, "excluded_wire_model_ids": ["w1"]}
            ]
        });
        let cand = json!({
            "provider_accesses": [{"provider_access_id": "acc1", "provider_id": "oauth_codex"}],
            "credentials": [{
                "credential_id": "c1",
                "provider_access_id": "acc1",
                "authorization": {
                    "models": [
                        {"creator_id": "openai", "model_id": "revoked"},
                        {"creator_id": "openai", "model_id": "partial"}
                    ]
                }
            }]
        });
        let out = suppress_recreated_codex_grants(&prev, &cand);
        let models = out["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["model_id"], "partial");
        assert_eq!(models[0]["excluded_wire_model_ids"], json!(["w1"]));
    }
}
