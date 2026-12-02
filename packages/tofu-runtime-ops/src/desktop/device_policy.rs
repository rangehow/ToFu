//! Pure-Rust core for `lib/desktop/device_policy.py`.

use serde_json::{json, Map, Value};

use crate::desktop::schemas::validate_device_policy;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_policy_validate",
    "desktop_policy_empty",
    "desktop_policy_checked_row",
    "desktop_policy_ceiling_tiers",
    "desktop_policy_intersect",
    "desktop_policy_permissions_view",
    "desktop_policy_permissions_listing",
    "desktop_policy_prepare_ceiling",
    "desktop_policy_mutate_plan",
];

const KINDS: &[&str] = &["computer", "server", "browser"];
const CEILING_TIERS: &[&str] = &["write", "exec", "gui", "egress", "codex_login"];
const LIVENESS_WINDOW_S: i64 = 15;

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn empty_policy(owner: i64) -> Value {
    json!({
        "version": 1,
        "owner": owner,
        "ceilings": {},
        "defaults": {
            "computer": Value::Null,
            "server": Value::Null,
            "browser": Value::Null,
        }
    })
}

fn intersect_tiers(home: &Map<String, Value>, device: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (tier, hval) in home {
        let allowed = is_truthy(Some(hval)) && is_truthy(device.get(tier));
        out.insert(tier.clone(), Value::Bool(allowed));
    }
    out
}

fn build_permissions_view(
    node_id: &str,
    home: &Map<String, Value>,
    device: Option<&Map<String, Value>>,
    rev: i64,
) -> OpsResult<Value> {
    let effective = match device {
        Some(dev) => intersect_tiers(home, dev),
        None => {
            let mut m = Map::new();
            for tier in home.keys() {
                m.insert(tier.clone(), Value::Bool(tier == "read"));
            }
            m
        }
    };
    let view = json!({
        "node_id": node_id,
        "home": Value::Object(home.clone()),
        "device": match device {
            Some(dev) => Value::Object(dev.clone()),
            None => Value::Null,
        },
        "effective": Value::Object(effective),
        "rev": rev,
    });
    validate_device_policy(&view, "DevicePermissions")?;
    Ok(view)
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_policy_validate" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_device_policy(value, name)?;
            Ok(Value::Bool(true))
        }
        "desktop_policy_empty" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            Ok(empty_policy(owner))
        }
        "desktop_policy_checked_row" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("Invalid device policy record"))?;
            let value = row
                .get("value")
                .ok_or_else(|| OpsError::value_error("missing value"))?;
            validate_device_policy(value, "PolicyRecord")?;
            let rec_owner = value.get("owner").and_then(Value::as_i64);
            let version = row.get("version").and_then(Value::as_i64);
            if rec_owner != Some(owner) || version.is_none_or(|v| v < 1) {
                return Err(OpsError::value_error(
                    "Device policy record escaped its owner",
                ));
            }
            Ok(json!({
                "value": value,
                "version": version.unwrap(),
            }))
        }
        "desktop_policy_ceiling_tiers" => {
            let node_id = payload.get("node_id").and_then(Value::as_str).unwrap_or("");
            let stored = payload
                .get("record")
                .and_then(Value::as_object)
                .and_then(|r| r.get("ceilings"))
                .and_then(Value::as_object)
                .and_then(|c| c.get(node_id))
                .and_then(Value::as_object);
            let mut tiers = Map::new();
            tiers.insert("read".into(), Value::Bool(true));
            for &tier in CEILING_TIERS {
                let allowed = stored.is_some_and(|s| is_truthy(s.get(tier)));
                tiers.insert(tier.into(), Value::Bool(allowed));
            }
            Ok(Value::Object(tiers))
        }
        "desktop_policy_intersect" => {
            let home = payload
                .get("home")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::type_error("home must be a dict"))?;
            let device = payload
                .get("device")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::type_error("device must be a dict"))?;
            Ok(Value::Object(intersect_tiers(home, device)))
        }
        "desktop_policy_permissions_view" => {
            let node_id = payload.get("node_id").and_then(Value::as_str).unwrap_or("");
            let home = payload
                .get("home")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("home must be a dict"))?;
            let device = payload.get("device").and_then(Value::as_object);
            let rev = payload.get("rev").and_then(Value::as_i64).unwrap_or(0);
            build_permissions_view(node_id, home, device, rev)
        }
        "desktop_policy_permissions_listing" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| OpsError::value_error("entries must be a list"))?;
            let rev = payload.get("rev").and_then(Value::as_i64).unwrap_or(0);
            let mut rows = Map::new();
            for entry in entries {
                let obj = entry
                    .as_object()
                    .ok_or_else(|| OpsError::value_error("entry must be an object"))?;
                let node_id = obj.get("node_id").and_then(Value::as_str).unwrap_or("");
                let home = obj
                    .get("home")
                    .and_then(Value::as_object)
                    .ok_or_else(|| OpsError::value_error("home must be an object"))?;
                let device = obj.get("device").and_then(Value::as_object);
                rows.insert(
                    node_id.to_string(),
                    build_permissions_view(node_id, home, device, rev)?,
                );
            }
            let listing = json!({
                "permissions": Value::Object(rows),
                "rev": rev,
                "liveness_window_s": LIVENESS_WINDOW_S,
            });
            validate_device_policy(&listing, "PermissionsListing")?;
            Ok(listing)
        }
        "desktop_policy_prepare_ceiling" => {
            let tiers = payload.get("tiers").unwrap_or(&Value::Null);
            let expected_revision = payload.get("expected_revision").unwrap_or(&Value::Null);
            let req = json!({
                "tiers": tiers,
                "expected_revision": expected_revision,
            });
            validate_device_policy(&req, "CeilingRequest")?;
            if expected_revision.as_i64().is_none() {
                return Err(OpsError::value_error(
                    "expected_revision must be an integer",
                ));
            }
            let node_id = payload
                .get("node_id")
                .and_then(Value::as_str)
                .filter(|s| {
                    let n = s.chars().count();
                    (1..=256).contains(&n)
                })
                .ok_or_else(|| OpsError::value_error("node_id is required"))?;
            let tiers_obj = tiers
                .as_object()
                .ok_or_else(|| OpsError::value_error("tiers must be an object"))?;
            let mut ceiling = Map::new();
            for &tier in CEILING_TIERS {
                ceiling.insert(tier.into(), Value::Bool(is_truthy(tiers_obj.get(tier))));
            }
            Ok(json!({
                "node_id": node_id,
                "ceiling": Value::Object(ceiling),
            }))
        }
        "desktop_policy_mutate_plan" => plan_mutate(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown device_policy op: {op}"
        ))),
    }
}

fn plan_mutate(payload: &Value) -> OpsResult<Value> {
    let value = payload
        .get("value")
        .cloned()
        .ok_or_else(|| OpsError::value_error("missing value"))?;
    let version = payload.get("version").and_then(Value::as_i64).unwrap_or(0);
    let has_nodes = payload
        .get("has_nodes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let keep_policy = payload
        .get("keep_policy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_next_in_nodes = payload
        .get("has_next_in_nodes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ceiling_write = payload.get("ceiling_write").and_then(Value::as_object);

    if let Some(cw) = ceiling_write {
        let expected = cw.get("expected").and_then(Value::as_i64).unwrap_or(-1);
        let cw_node_id = cw.get("node_id").and_then(Value::as_str).unwrap_or("");
        let cw_ceiling = cw.get("ceiling").unwrap_or(&Value::Null);
        if version != expected {
            let lcw = value.get("last_ceiling_write").and_then(Value::as_str);
            let stored = value
                .get("ceilings")
                .and_then(Value::as_object)
                .and_then(|c| c.get(cw_node_id));
            if version == expected + 1 && lcw == Some(cw_node_id) && stored == Some(cw_ceiling) {
                return Ok(json!({
                    "action": if has_nodes { "recover_check_only" } else { "recover_no_nodes" },
                    "value": value,
                    "version": version,
                }));
            }
            return Ok(json!({
                "action": "stale",
                "message": "Device permissions changed; reread before saving.",
            }));
        }
    }

    let op_kind = payload
        .get("op_kind")
        .and_then(Value::as_str)
        .unwrap_or("custom");
    let op_args = payload.get("op_args").and_then(Value::as_object);

    let mut updated_opt: Option<Value> = match op_kind {
        "noop" => Some(value.clone()),
        "custom" => payload.get("updated").cloned().filter(|v| !v.is_null()),
        "set_ceiling" => {
            let mut next = value.clone();
            let node_id = op_args
                .and_then(|a| a.get("node_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ceiling = op_args
                .and_then(|a| a.get("ceiling"))
                .cloned()
                .unwrap_or(Value::Null);
            if let Some(ceilings) = next.get_mut("ceilings").and_then(Value::as_object_mut) {
                ceilings.insert(node_id.to_string(), ceiling);
            }
            Some(next)
        }
        "set_defaults" => {
            let mut next = value.clone();
            if let Some(changes) = op_args
                .and_then(|a| a.get("changes"))
                .and_then(Value::as_object)
            {
                if let Some(defaults) = next.get_mut("defaults").and_then(Value::as_object_mut) {
                    for (k, v) in changes {
                        defaults.insert(k.clone(), v.clone());
                    }
                }
            }
            Some(next)
        }
        "forget_node" => {
            let mut next = value.clone();
            let node_id = op_args
                .and_then(|a| a.get("node_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(ceilings) = next.get_mut("ceilings").and_then(Value::as_object_mut) {
                ceilings.remove(node_id);
            }
            if let Some(defaults) = next.get_mut("defaults").and_then(Value::as_object_mut) {
                for &k in KINDS {
                    if defaults.get(k).and_then(Value::as_str) == Some(node_id) {
                        defaults.insert(k.to_string(), Value::Null);
                    }
                }
            }
            Some(next)
        }
        "transfer_node" => {
            let mut next = value.clone();
            let old_id = op_args
                .and_then(|a| a.get("old_node_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let new_id = op_args
                .and_then(|a| a.get("new_node_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(ceilings) = next.get_mut("ceilings").and_then(Value::as_object_mut) {
                if let Some(ceiling) = ceilings.remove(old_id) {
                    ceilings.entry(new_id.to_string()).or_insert(ceiling);
                }
            }
            if let Some(defaults) = next.get_mut("defaults").and_then(Value::as_object_mut) {
                for &k in KINDS {
                    if defaults.get(k).and_then(Value::as_str) == Some(old_id) {
                        defaults.insert(k.to_string(), Value::String(new_id.to_string()));
                    }
                }
            }
            Some(next)
        }
        _ => {
            return Err(OpsError::value_error(format!(
                "unknown mutate op_kind: {op_kind}"
            )))
        }
    };

    let unchanged = match &updated_opt {
        None => true,
        Some(u) => u == &value,
    };

    if unchanged {
        if !has_nodes {
            return Ok(json!({
                "action": "return_unchanged",
                "value": value,
                "version": version,
            }));
        }
        if keep_policy || !has_next_in_nodes {
            return Ok(json!({
                "action": "commit_check_only",
                "value": value,
                "version": version,
            }));
        }
    }

    let mut updated = updated_opt.take().unwrap_or_else(|| value.clone());
    if let Some(obj) = updated.as_object_mut() {
        if let Some(cw) = ceiling_write {
            let cw_node_id = cw.get("node_id").and_then(Value::as_str).unwrap_or("");
            obj.insert(
                "last_ceiling_write".into(),
                Value::String(cw_node_id.to_string()),
            );
        } else {
            obj.remove("last_ceiling_write");
        }
    }
    validate_device_policy(&updated, "PolicyRecord")?;
    Ok(json!({
        "action": "commit",
        "value": updated,
        "version": version,
    }))
}
