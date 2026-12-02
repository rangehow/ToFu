//! Pure-Rust provider-bound wire evidence comparison (mirrors `_wire.py` & `wire_fingerprint_diff.py`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::cache_tracking::policy::{
    cache_ttl_window_s, value_to_py_str, EDITABLE_TAIL_COUNT, MIN_CACHE_MISS_TOKENS,
};
use crate::rpc::RpcError;

const NON_MESSAGE_WIRE_CULPRITS: [&str; 7] = [
    "<hoisted>",
    "<bytes>system",
    "<bytes>tools",
    "<bytes>controls",
    "<breakpoint-lost>",
    "<ttl-flip>",
    "<mid-out-of-window>",
];

fn non_negative_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().filter(|&i| i >= 0),
        _ => None,
    }
}

pub fn wire_evidence_from_usage(usage: Option<&Value>) -> Value {
    let Some(Value::Object(u)) = usage else {
        return json!({
            "fingerprint": null,
            "static_prefix": "",
            "system": null,
            "markers": null,
            "message_bytes": null,
            "field_bytes": null,
            "region": null,
            "controls": null,
            "routing": null,
            "tool_count": null,
            "tool_name_bytes": null,
            "tool_name_budget_bytes": null,
        });
    };
    let surface = u.get("_wire_tool_surface").and_then(Value::as_object);
    let static_prefix = u
        .get("_wire_static")
        .and_then(|v| match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            other => Some(value_to_py_str(other)),
        })
        .unwrap_or_default();
    json!({
        "fingerprint": u.get("_wire_fp").cloned().unwrap_or(Value::Null),
        "static_prefix": static_prefix,
        "system": u.get("_wire_system").cloned().unwrap_or(Value::Null),
        "markers": u.get("_wire_markers").cloned().unwrap_or(Value::Null),
        "message_bytes": u.get("_wire_bytes").cloned().unwrap_or(Value::Null),
        "field_bytes": u.get("_wire_field_bytes").cloned().unwrap_or(Value::Null),
        "region": u.get("_wire_region").cloned().unwrap_or(Value::Null),
        "controls": u.get("_wire_controls").cloned().unwrap_or(Value::Null),
        "routing": u.get("_wire_routing").cloned().unwrap_or(Value::Null),
        "tool_count": surface.and_then(|s| non_negative_int(s.get("count"))),
        "tool_name_bytes": surface.and_then(|s| non_negative_int(s.get("name_bytes"))),
        "tool_name_budget_bytes": surface.and_then(|s| non_negative_int(s.get("name_budget_bytes"))),
    })
}

fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
            format!("'{escaped}'")
        }
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(py_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

pub fn describe_control_change(
    previous: Option<&Value>,
    current: Option<&Value>,
    model_change: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let (Some(Value::Object(p)), Some(Value::Object(c))) = (previous, current) {
        let mut keys = BTreeSet::new();
        for k in p.keys() {
            keys.insert(k.as_str());
        }
        for k in c.keys() {
            keys.insert(k.as_str());
        }
        for name in keys {
            let pv = p.get(name).unwrap_or(&Value::Null);
            let cv = c.get(name).unwrap_or(&Value::Null);
            if pv != cv {
                parts.push(format!("{name}: {} → {}", py_repr(pv), py_repr(cv)));
            }
        }
    }
    if let Some(mc) = model_change.filter(|s| !s.is_empty()) {
        parts.push(format!("model: {mc}"));
    }
    if parts.is_empty() {
        "speed / tool_choice / thinking / effort (values not captured)".into()
    } else {
        parts.join("; ")
    }
}

fn result_blocks(entry: &Map<String, Value>, key: &str) -> Vec<(String, Value)> {
    if let Some(Value::Array(blocks)) = entry.get("blocks") {
        return blocks
            .iter()
            .filter_map(|b| {
                let arr = b.as_array()?;
                let k = arr.first().map(value_to_py_str).unwrap_or_default();
                let h = arr.get(1).cloned().unwrap_or(Value::Null);
                Some((k, h))
            })
            .collect();
    }
    if let Some(Value::Object(fields)) = entry.get("fields") {
        if let Some(tr) = fields.get("tool_result") {
            let k = entry
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(key)
                .to_string();
            return vec![(k, tr.clone())];
        }
    }
    Vec::new()
}

fn changed_result_keys(
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    key: &str,
) -> Vec<String> {
    if !old.contains_key("blocks") && !new.contains_key("blocks") {
        return vec![key.to_string()];
    }
    let ob = result_blocks(old, key);
    let nb = result_blocks(new, key);
    let mut changed = Vec::new();
    let max_len = ob.len().max(nb.len());
    for i in 0..max_len {
        let before = ob.get(i);
        let after = nb.get(i);
        if before != after {
            let rk = after
                .or(before)
                .map(|(k, _)| k.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(key)
                .to_string();
            if !changed.contains(&rk) {
                changed.push(rk);
            }
        }
    }
    if changed.is_empty() {
        vec![key.to_string()]
    } else {
        changed
    }
}

pub fn diff_canonical(old: &[Value], new: &[Value], max_report: usize) -> Vec<String> {
    let mut changes = Vec::new();
    let n = old.len().min(new.len());
    let empty = Map::new();
    for i in 0..n {
        let o = old[i].as_object().unwrap_or(&empty);
        let nw = new[i].as_object().unwrap_or(&empty);
        let of = o.get("fields").and_then(Value::as_object).unwrap_or(&empty);
        let nf = nw
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        if of == nf {
            continue;
        }
        let fallback_key = format!("[{i}]");
        let key = nw
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                o.get("key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&fallback_key);
        let mut fields = BTreeSet::new();
        for k in of.keys() {
            fields.insert(k.as_str());
        }
        for k in nf.keys() {
            fields.insert(k.as_str());
        }
        for field in fields {
            if of.get(field) != nf.get(field) {
                let ckeys = if field == "tool_result" {
                    changed_result_keys(o, nw, key)
                } else {
                    vec![key.to_string()]
                };
                for ck in ckeys {
                    changes.push(format!("{ck}.{field}"));
                    if changes.len() >= max_report {
                        changes.push("…".into());
                        return changes;
                    }
                }
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("len {}→{}", old.len(), new.len()));
    }
    changes
}

pub fn first_changed_index(old: &[Value], new: &[Value]) -> i64 {
    let n = old.len().min(new.len());
    let empty = Map::new();
    for i in 0..n {
        let of = old[i]
            .as_object()
            .and_then(|m| m.get("fields"))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let nf = new[i]
            .as_object()
            .and_then(|m| m.get("fields"))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        if of != nf {
            return i as i64;
        }
    }
    -1
}

pub fn first_changed_byte_index(old: &[Value], new: &[Value]) -> i64 {
    let n = old.len().min(new.len());
    for i in 0..n {
        let oh = old[i].as_object().and_then(|m| m.get("h"));
        let nh = new[i].as_object().and_then(|m| m.get("h"));
        if oh != nh {
            return i as i64;
        }
    }
    -1
}

pub fn diff_byte_prefix(old: &[Value], new: &[Value], max_report: usize) -> Vec<String> {
    let mut changes = Vec::new();
    let n = old.len().min(new.len());
    for i in 0..n {
        let o = old[i].as_object();
        let nw = new[i].as_object();
        let oh = o.and_then(|m| m.get("h"));
        let nh = nw.and_then(|m| m.get("h"));
        if oh != nh {
            let fallback_key = format!("[{i}]");
            let key = nw
                .and_then(|m| m.get("key"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    o.and_then(|m| m.get("key"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(&fallback_key);
            changes.push(format!("<bytes>{key}"));
            if changes.len() >= max_report {
                changes.push("…".into());
                return changes;
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("byte-len {}→{}", old.len(), new.len()));
    }
    changes
}

pub fn diff_byte_field_prefix(old: &[Value], new: &[Value], max_report: usize) -> Vec<String> {
    let mut changes = Vec::new();
    let n = old.len().min(new.len());
    let empty = Map::new();
    for i in 0..n {
        let o = old[i].as_object().unwrap_or(&empty);
        let nw = new[i].as_object().unwrap_or(&empty);
        let of = o.get("fields").and_then(Value::as_object).unwrap_or(&empty);
        let nf = nw
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        if of == nf {
            continue;
        }
        let fallback_key = format!("[{i}]");
        let key = nw
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                o.get("key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&fallback_key);
        let mut fields = BTreeSet::new();
        for k in of.keys() {
            fields.insert(k.as_str());
        }
        for k in nf.keys() {
            fields.insert(k.as_str());
        }
        for field in fields {
            if of.get(field) != nf.get(field) {
                changes.push(format!("<bytes>{key}{{{field}}}"));
                if changes.len() >= max_report {
                    changes.push("…".into());
                    return changes;
                }
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("byte-field-len {}→{}", old.len(), new.len()));
    }
    changes
}

pub fn diff_byte_region(
    old: Option<&Map<String, Value>>,
    new: Option<&Map<String, Value>>,
) -> Vec<String> {
    let (Some(o), Some(n)) = (old, new) else {
        return Vec::new();
    };
    if o.is_empty() || n.is_empty() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for fld in ["system", "tools"] {
        if o.get(fld) != n.get(fld) {
            changes.push(format!("<bytes>{fld}"));
        }
    }
    if let (Some(oc), Some(nc)) = (o.get("controls"), n.get("controls")) {
        if oc != nc {
            changes.push("<bytes>controls".into());
        }
    }
    changes
}

pub fn diff_routing(
    old: Option<&Map<String, Value>>,
    new: Option<&Map<String, Value>>,
) -> Vec<String> {
    let (Some(o), Some(n)) = (old, new) else {
        return Vec::new();
    };
    if o.is_empty() || n.is_empty() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for fld in ["key", "beta", "endpoint"] {
        if o.get(fld) != n.get(fld) {
            changes.push(format!("<ns>{fld}"));
        }
    }
    let oa = o.get("affinity").map(value_to_py_str).unwrap_or_default();
    let na = n.get("affinity").map(value_to_py_str).unwrap_or_default();
    if oa != na {
        changes.push("<ns>affinity".into());
    }
    changes
}

pub fn markers_regressed(prev: Option<&Value>, cur: Option<&Value>) -> bool {
    let (Some(Value::Object(p)), Some(Value::Object(c))) = (prev, cur) else {
        return false;
    };
    let p_count = p.get("count").and_then(Value::as_i64).unwrap_or(0);
    let c_count = c.get("count").and_then(Value::as_i64).unwrap_or(0);
    if c_count < p_count {
        return true;
    }
    if p.get("sys").and_then(Value::as_i64).unwrap_or(0)
        != c.get("sys").and_then(Value::as_i64).unwrap_or(0)
    {
        return true;
    }
    p.get("tools").and_then(Value::as_i64).unwrap_or(0)
        != c.get("tools").and_then(Value::as_i64).unwrap_or(0)
}

pub fn markers_ttl_flipped(prev: Option<&Value>, cur: Option<&Value>) -> bool {
    let (Some(Value::Object(p)), Some(Value::Object(c))) = (prev, cur) else {
        return false;
    };
    let (Some(Value::Array(pt)), Some(Value::Array(ct))) = (p.get("ttls"), c.get("ttls")) else {
        return false;
    };
    let mut pm: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pair in pt {
        if let Value::Array(arr) = pair {
            if arr.len() >= 2 {
                pm.entry(value_to_py_str(&arr[0]))
                    .or_default()
                    .insert(value_to_py_str(&arr[1]));
            }
        }
    }
    let mut cm: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pair in ct {
        if let Value::Array(arr) = pair {
            if arr.len() >= 2 {
                cm.entry(value_to_py_str(&arr[0]))
                    .or_default()
                    .insert(value_to_py_str(&arr[1]));
            }
        }
    }
    for (slot, pset) in &pm {
        if let Some(cset) = cm.get(slot) {
            if pset != cset {
                return true;
            }
        }
    }
    false
}

pub fn mid_anchor_out_of_window(cur: Option<&Value>, lookback: i64) -> bool {
    let Some(Value::Object(c)) = cur else {
        return false;
    };
    let blocks = match c.get("body_msg_blocks") {
        Some(Value::Array(arr)) => arr,
        _ => match c.get("msg_blocks") {
            Some(Value::Array(arr)) => arr,
            _ => return false,
        },
    };
    if blocks.len() < 2 {
        return false;
    }
    let mut min_v = i64::MAX;
    let mut max_v = i64::MIN;
    for b in blocks {
        if let Some(v) = b.as_i64() {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
    }
    if min_v == i64::MAX {
        return false;
    }
    (max_v - min_v) > lookback
}

fn affinity_selects_cache_domain(evidence: &str) -> bool {
    let head = evidence.split('@').next().unwrap_or("");
    head.split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .any(|carrier| carrier == "mt-session-id")
}

pub fn detect_namespace_switch(payload: &Value) -> Value {
    let current_routing = payload.get("current_routing").and_then(Value::as_object);
    let prev_routing = payload.get("previous_routing").and_then(Value::as_object);
    let prev_call_count = payload
        .get("previous_call_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let was_compaction = payload
        .get("was_compaction")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");

    let (Some(cur), Some(prev)) = (current_routing, prev_routing) else {
        return json!({
            "namespace_switch": [],
            "namespace_verified_same": false,
            "logs": [],
        });
    };
    if prev_call_count <= 0 || was_compaction {
        return json!({
            "namespace_switch": [],
            "namespace_verified_same": false,
            "logs": [],
        });
    }

    let mut logs: Vec<Value> = Vec::new();
    let mut ns_switch = diff_routing(Some(prev), Some(cur));
    let ns_verified_same = ns_switch.is_empty();
    let affinity = cur.get("affinity").and_then(Value::as_str).unwrap_or("");
    let prev_affinity = prev.get("affinity").and_then(Value::as_str).unwrap_or("");
    if ns_switch.iter().any(|c| c == "<ns>key")
        && !affinity.is_empty()
        && affinity == prev_affinity
        && affinity_selects_cache_domain(affinity)
    {
        ns_switch.retain(|c| c != "<ns>key");
        logs.push(json!({
            "level": "info",
            "message": format!(
                "[CacheTrack] conv={conv_id} call={} API key changed under cache affinity carrier {affinity}; that hop picks the cache domain, so the key is not a cache namespace switch.",
                prev_call_count + 1
            ),
        }));
    }
    if !ns_switch.is_empty() {
        logs.push(json!({
            "level": "info",
            "message": format!(
                "[CacheTrack] conv={conv_id} call={} cache namespace switch: the request routing changed between turns; the cache outcome is classified below. changed=[{}] prev={} cur={}",
                prev_call_count + 1,
                ns_switch.join(", "),
                py_repr(&Value::Object(prev.clone())),
                py_repr(&Value::Object(cur.clone())),
            ),
        }));
    }
    json!({
        "namespace_switch": ns_switch,
        "namespace_verified_same": ns_verified_same,
        "logs": logs,
    })
}

pub fn compare_durable_baseline(payload: &Value) -> Value {
    let empty = Map::new();
    let baseline = payload
        .get("baseline")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let cache_read = payload.get("cache_read").and_then(Value::as_i64);

    let mut culprits = Vec::new();
    let mut logs: Vec<Value> = Vec::new();

    let hoisted = baseline
        .get("hoisted")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(ev_sys) = evidence.get("system").and_then(Value::as_object) {
        for field in ["system", "tools"] {
            let h_val = hoisted
                .get(field)
                .filter(|v| !v.is_null() && v.as_str() != Some(""));
            let e_val = ev_sys
                .get(field)
                .filter(|v| !v.is_null() && v.as_str() != Some(""));
            if let (Some(hv), Some(ev)) = (h_val, e_val) {
                if hv != ev {
                    culprits.push(format!("<hoisted>.{field}"));
                }
            }
        }
    }

    let region = baseline
        .get("region")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cur_region = evidence
        .get("region")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut reg_old = Map::new();
    let mut reg_new = Map::new();
    for (k, v) in region {
        if cur_region
            .get(k)
            .is_some_and(|cv| !cv.is_null() && cv.as_str() != Some(""))
        {
            reg_old.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in cur_region {
        if region
            .get(k)
            .is_some_and(|rv| !rv.is_null() && rv.as_str() != Some(""))
        {
            reg_new.insert(k.clone(), v.clone());
        }
    }
    culprits.extend(diff_byte_region(Some(&reg_old), Some(&reg_new)));

    let cached_prefix = baseline.get("read").and_then(Value::as_i64).unwrap_or(0)
        + baseline.get("write").and_then(Value::as_i64).unwrap_or(0);
    if culprits.iter().any(|c| c == "<bytes>controls") {
        let keep = cache_read.is_some_and(|cr| {
            (cr as f64) < (cached_prefix as f64) * 0.95
                && (cached_prefix - cr) >= MIN_CACHE_MISS_TOKENS
        });
        if !keep {
            culprits.retain(|c| c != "<bytes>controls");
        }
    }

    let base_model = baseline.get("model").and_then(Value::as_str).unwrap_or("");
    let model_change = if !base_model.is_empty() && !model.is_empty() && base_model != model {
        Some(format!("{base_model} → {model}"))
    } else {
        None
    };
    if model_change.is_some() {
        culprits.push("<model>".into());
    }
    if culprits.iter().any(|c| c == "<bytes>controls") || model_change.is_some() {
        let cr_str = cache_read
            .map(|v| v.to_string())
            .unwrap_or_else(|| "None".into());
        let prev_read = baseline.get("read").and_then(Value::as_i64).unwrap_or(0);
        let desc = describe_control_change(
            baseline.get("controls"),
            evidence.get("controls"),
            model_change.as_deref(),
        );
        logs.push(json!({
            "level": "warning",
            "message": format!(
                "[CacheTrack] conv={conv_id} call=1 ⚠ CACHE CONTROLS CHANGED since the persisted predecessor round: {desc} (comparable read {cr_str}, predecessor read {prev_read})."
            ),
        }));
    }

    let routing_diff = diff_routing(
        baseline.get("routing").and_then(Value::as_object),
        evidence.get("routing").and_then(Value::as_object),
    );
    json!({
        "culprits": culprits,
        "routing_diff": routing_diff,
        "logs": logs,
    })
}

pub fn compare_wire_evidence(payload: &Value) -> Value {
    let empty = Map::new();
    let prev = payload
        .get("prev")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let was_compaction = payload
        .get("was_compaction")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_covers = payload
        .get("expected_covers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_rewrite_index = payload
        .get("expected_rewrite_index")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let api_first_changed = payload
        .get("api_first_changed")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let client_changes = payload
        .get("client_changes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let message_count = payload
        .get("message_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = payload.get("cache_read").and_then(Value::as_i64);

    let prev_call_count = prev.get("call_count").and_then(Value::as_i64).unwrap_or(0);
    let prev_message_count = prev
        .get("message_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_last_read = prev
        .get("last_cache_read_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_last_write = prev
        .get("last_cache_write_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let ev_fp = evidence.get("fingerprint").and_then(Value::as_array);
    let prev_fp = prev.get("wire_fp").and_then(Value::as_array);
    let ev_bytes = evidence.get("message_bytes").and_then(Value::as_array);
    let prev_bytes = prev.get("wire_bytes").and_then(Value::as_array);

    let wire_available = ev_fp.is_some();
    let wire_comparable =
        wire_available && prev_call_count > 0 && prev_fp.is_some() && !was_compaction;
    let wire_bytes_comparable = ev_bytes.is_some() && prev_bytes.is_some();

    let mut wire_prefix_changed = false;
    let mut wire_culprits: Vec<String> = Vec::new();
    let mut first_changed_idx: i64 = -1;
    let mut mutation_inside_prior_prefix = false;
    let mut advertised_rewrite = expected_covers && client_changes.is_empty();
    let mut logs: Vec<Value> = Vec::new();

    if wire_comparable {
        let p_fp = prev_fp.unwrap();
        let e_fp = ev_fp.unwrap();
        let shared = p_fp.len();
        wire_culprits = diff_canonical(&p_fp[..shared], &e_fp[..shared.min(e_fp.len())], 8);

        if let (Some(e_sys), Some(p_sys)) = (
            evidence.get("system").and_then(Value::as_object),
            prev.get("wire_system").and_then(Value::as_object),
        ) {
            for fld in ["system", "tools"] {
                if p_sys.get(fld) != e_sys.get(fld) {
                    wire_culprits.push(format!("<hoisted>.{fld}"));
                }
            }
        }

        if markers_regressed(prev.get("wire_markers"), evidence.get("markers")) {
            wire_culprits.push("<breakpoint-lost>".into());
        }
        if markers_ttl_flipped(prev.get("wire_markers"), evidence.get("markers")) {
            wire_culprits.push("<ttl-flip>".into());
        }

        if wire_culprits.is_empty() {
            if let (Some(eb), Some(pb)) = (ev_bytes, prev_bytes) {
                let bshared = pb.len();
                let byte_culprits =
                    diff_byte_prefix(&pb[..bshared], &eb[..bshared.min(eb.len())], 8);
                if !byte_culprits.is_empty() {
                    wire_culprits.extend(byte_culprits.iter().cloned());
                    let mut field_culprits = Vec::new();
                    if let (Some(efb), Some(pfb)) = (
                        evidence.get("field_bytes").and_then(Value::as_array),
                        prev.get("wire_field_bytes").and_then(Value::as_array),
                    ) {
                        let ff_shared = pfb.len();
                        field_culprits = diff_byte_field_prefix(
                            &pfb[..ff_shared],
                            &efb[..ff_shared.min(efb.len())],
                            8,
                        );
                    }
                    let bc_str = byte_culprits
                        .iter()
                        .take(8)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    let fc_str = field_culprits
                        .iter()
                        .take(8)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    logs.push(json!({
                        "level": "warning",
                        "message": format!(
                            "[CacheTrack] conv={conv_id} call={} ⚠ WIRE BYTES DIVERGED while canonical fingerprint matched — a canonical-invisible change (reasoning_details rebuild / same-role merge / field reorder / protocol switch) altered the real sent bytes. changed=[{}] field=[{}]",
                            prev_call_count + 1,
                            if bc_str.is_empty() { "?" } else { &bc_str },
                            if fc_str.is_empty() { "?" } else { &fc_str },
                        ),
                    }));
                }
            }
        }

        if let (Some(er), Some(pr)) = (
            evidence.get("region").and_then(Value::as_object),
            prev.get("wire_region").and_then(Value::as_object),
        ) {
            let mut region_culprits = diff_byte_region(Some(pr), Some(er));
            if region_culprits.iter().any(|c| c == "<bytes>controls") {
                region_culprits.retain(|c| c != "<bytes>controls");
                let cached_prefix = prev_last_read + prev_last_write;
                if let Some(cr) = cache_read {
                    if (cr as f64) < (cached_prefix as f64) * 0.95
                        && (cached_prefix - cr) >= MIN_CACHE_MISS_TOKENS
                    {
                        wire_culprits.push("<bytes>controls".into());
                        let desc = describe_control_change(
                            prev.get("wire_controls"),
                            evidence.get("controls"),
                            client_changes.get("model").and_then(Value::as_str),
                        );
                        logs.push(json!({
                            "level": "warning",
                            "message": format!(
                                "[CacheTrack] conv={conv_id} call={} ⚠ CACHE CONTROLS CHANGED: {desc} differ from last round and the read ({cr}) fell short of the cached prefix ({cached_prefix}); these controls invalidate cached message blocks.",
                                prev_call_count + 1
                            ),
                        }));
                    }
                }
            }
            if !region_culprits.is_empty() {
                wire_culprits.extend(region_culprits.iter().cloned());
                let canonical_region_changed =
                    wire_culprits.iter().any(|c| c.starts_with("<hoisted>."));
                if canonical_region_changed {
                    let joined = wire_culprits
                        .iter()
                        .take(8)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    logs.push(json!({
                        "level": "warning",
                        "message": format!(
                            "[CacheTrack] conv={conv_id} call={} ⚠ HOISTED REGION CHANGED in both canonical and raw fingerprints — the provider-bound system/tools cache-key bytes changed. changed=[{}]",
                            prev_call_count + 1,
                            if joined.is_empty() { "?" } else { &joined },
                        ),
                    }));
                } else {
                    let joined = region_culprits.join(", ");
                    logs.push(json!({
                        "level": "warning",
                        "message": format!(
                            "[CacheTrack] conv={conv_id} call={} ⚠ HOISTED REGION BYTES DIVERGED while the lossy system fingerprint matched — a canonical-invisible change (system block reorder / wrapping flip / per-turn re-serialization / tool-param key reorder) altered the real cached-prefix bytes. changed=[{}]",
                            prev_call_count + 1,
                            if joined.is_empty() { "?" } else { &joined },
                        ),
                    }));
                }
            }
        }

        if wire_culprits.is_empty()
            && !was_compaction
            && mid_anchor_out_of_window(evidence.get("markers"), 20)
            && prev_last_read > MIN_CACHE_MISS_TOKENS
            && cache_read.is_some_and(|cr| {
                (cr as f64) < (prev_last_read as f64) * 0.95
                    && (prev_last_read - cr) >= MIN_CACHE_MISS_TOKENS
            })
        {
            wire_culprits.push("<mid-out-of-window>".into());
        }

        wire_prefix_changed = !wire_culprits.is_empty();
        if wire_prefix_changed {
            let mut position_space = shared;
            let mut fci = first_changed_index(&p_fp[..shared], &e_fp[..shared.min(e_fp.len())]);
            if fci < 0 {
                if let (Some(pb), Some(eb)) = (prev_bytes, ev_bytes) {
                    let bshared = pb.len();
                    position_space = bshared;
                    fci = first_changed_byte_index(&pb[..bshared], &eb[..bshared.min(eb.len())]);
                }
            }
            let prior_prefix_boundary = position_space.saturating_sub(EDITABLE_TAIL_COUNT) as i64;
            let inside_prior_prefix = fci >= 0 && fci < prior_prefix_boundary;
            first_changed_idx = fci;
            mutation_inside_prior_prefix = inside_prior_prefix;

            advertised_rewrite = advertised_rewrite
                && wire_culprits.iter().all(|c| {
                    !NON_MESSAGE_WIRE_CULPRITS
                        .iter()
                        .any(|prefix| c.starts_with(prefix))
                });
            let joined = wire_culprits
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let changed_s = if joined.is_empty() { "?" } else { &joined };
            if advertised_rewrite {
                logs.push(json!({
                    "level": "info",
                    "message": format!(
                        "[CacheTrack] conv={conv_id} call={} wire prefix rewritten by an advertised compaction (api-form change at {api_first_changed} >= advertised index {expected_rewrite_index}). changed=[{changed_s}] first_changed_idx={fci} prior_prefix_boundary={prior_prefix_boundary}",
                        prev_call_count + 1
                    ),
                }));
            } else {
                let inside_py = if inside_prior_prefix { "True" } else { "False" };
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[CacheTrack] conv={conv_id} call={} ⚠ WIRE PREFIX CHANGED: the ACTUAL sent bytes differ from last round — client-caused miss. changed=[{changed_s}] first_changed_idx={fci} prior_prefix_boundary={prior_prefix_boundary} prev_wire_msg_count={position_space} prev_msg_count={prev_message_count} cur_msg_count={message_count} inside_prior_cached_prefix={inside_py}",
                        prev_call_count + 1
                    ),
                }));
            }
        }
    }

    json!({
        "comparable": wire_comparable,
        "bytes_comparable": wire_bytes_comparable,
        "prefix_changed": wire_prefix_changed,
        "culprits": wire_culprits,
        "first_changed_index": first_changed_idx,
        "mutation_inside_prior_prefix": mutation_inside_prior_prefix,
        "advertised_rewrite": advertised_rewrite,
        "ttl_window_s": cache_ttl_window_s(prev.get("wire_markers")),
        "logs": logs,
    })
}

pub fn dispatch_wire(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.wire_evidence_from_usage" => Ok(wire_evidence_from_usage(payload.get("usage"))),
        "cache.describe_control_change" => Ok(Value::String(describe_control_change(
            payload.get("previous"),
            payload.get("current"),
            payload.get("model_change").and_then(Value::as_str),
        ))),
        "cache.detect_namespace_switch" => Ok(detect_namespace_switch(payload)),
        "cache.compare_durable_baseline" => Ok(compare_durable_baseline(payload)),
        "cache.compare_wire_evidence" => Ok(compare_wire_evidence(payload)),
        _ => Err(RpcError::value(format!("unknown cache wire op: {op}"))),
    }
}
