//! Pure-Rust tool registry metadata, registration validation, contribution
//! planning, bundled optional plugin discovery, and inventory row builder.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::contracts::{adapt_legacy_search_document, tool_schema_name};
use crate::error::{ToolsError, ToolsResult};
use crate::registry_specs_data::{
    BUILTIN_SPECS_JSON, BUNDLED_DISCOVERY_ALIASES_JSON, OPTIONAL_SPECS_JSON,
};

fn parse_json(raw: &str, label: &str) -> ToolsResult<Value> {
    serde_json::from_str(raw)
        .map_err(|e| ToolsError::runtime_error(format!("invalid {label} JSON: {e}")))
}

pub fn builtin_specs_catalog() -> ToolsResult<Value> {
    parse_json(BUILTIN_SPECS_JSON, "builtin_specs")
}

pub fn optional_specs_catalog() -> ToolsResult<Value> {
    parse_json(OPTIONAL_SPECS_JSON, "optional_specs")
}

pub fn bundled_discovery_aliases() -> ToolsResult<Value> {
    parse_json(BUNDLED_DISCOVERY_ALIASES_JSON, "bundled_discovery_aliases")
}

fn str_set(val: Option<&Value>) -> BTreeSet<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn ordinary_claims(spec: &Value) -> BTreeSet<String> {
    let mut claims = str_set(spec.get("provides"));
    let handler_special = spec
        .get("handler_special")
        .and_then(Value::as_str)
        .unwrap_or("");
    if handler_special.is_empty() {
        claims.extend(str_set(spec.get("handler_names")));
    }
    claims
}

fn fmt_py_list(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", inner.join(", "))
}

fn fmt_py_repr_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Validate a `ToolSpec` registration against existing registered specs.
///
/// Mirrors `lib/tools/registry/_spec.py::_register_tool_spec_unlocked`.
pub fn validate_tool_spec_registration(payload: &Value) -> ToolsResult<Value> {
    let spec = payload
        .get("spec")
        .ok_or_else(|| ToolsError::value_error("missing spec"))?;
    let existing_specs = payload
        .get("existing_specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut replace = payload
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let env_caps: BTreeSet<String> = str_set(payload.get("env_capabilities"));
    let timeout_min = payload
        .get("timeout_min")
        .and_then(Value::as_i64)
        .unwrap_or(1_000);
    let timeout_max = payload
        .get("timeout_max")
        .and_then(Value::as_i64)
        .unwrap_or(1_800_000);

    let key = spec.get("key").and_then(Value::as_str).unwrap_or("");
    let source = spec.get("source").and_then(Value::as_str).unwrap_or("");
    let plugin_name = spec
        .get("plugin_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host_owned = spec
        .get("host_owned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_handler = spec
        .get("has_handler")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let handler_special = spec
        .get("handler_special")
        .and_then(Value::as_str)
        .unwrap_or("");
    let phase = spec.get("phase").and_then(Value::as_str).unwrap_or("");
    let discovery_policy = spec
        .get("discovery_policy")
        .and_then(Value::as_str)
        .unwrap_or("");

    let provides = str_set(spec.get("provides"));
    let handler_names = str_set(spec.get("handler_names"));
    let write_tools = str_set(spec.get("write_tools"));
    let idempotent_tools = str_set(spec.get("idempotent_tools"));
    let confirmation_tools = str_set(spec.get("confirmation_tools"));
    let auto_approval_tools = str_set(spec.get("auto_approval_tools"));
    let compatibility_tools = str_set(spec.get("compatibility_tools"));
    let contextual_tools = str_set(spec.get("contextual_tools"));

    if source != "builtin" && source != "plugin" {
        return Err(ToolsError::value_error(format!(
            "ToolSpec {} source must be builtin or plugin, got {}",
            fmt_py_repr_str(key),
            fmt_py_repr_str(source)
        )));
    }
    if has_handler && handler_special.is_empty() && handler_names.is_empty() && provides.is_empty() {
        return Err(ToolsError::value_error(format!(
            "ToolSpec {} has a handler but no dispatch names",
            fmt_py_repr_str(key)
        )));
    }

    for policy_name in [
        "idempotent_tools",
        "programmatic_tools",
        "confirmation_tools",
        "unchanged_receipt_tools",
        "auto_approval_tools",
        "saved_conversation_tools",
    ] {
        let policy_set = str_set(spec.get(policy_name));
        let undeclared: Vec<String> = policy_set.difference(&provides).cloned().collect();
        if !undeclared.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} {policy_name} contains undeclared tool names: {}",
                fmt_py_repr_str(key),
                fmt_py_list(&undeclared)
            )));
        }
    }

    if let Some(cacheable) = spec.get("cacheable_tools") {
        if !cacheable.is_null() {
            let cache_set = str_set(Some(cacheable));
            let undeclared: Vec<String> = cache_set.difference(&provides).cloned().collect();
            if !undeclared.is_empty() {
                return Err(ToolsError::value_error(format!(
                    "ToolSpec {} cacheable_tools contains undeclared tool names: {}",
                    fmt_py_repr_str(key),
                    fmt_py_list(&undeclared)
                )));
            }
        }
    }

    if let Some(rec_map) = spec
        .get("result_recovery_by_name")
        .and_then(Value::as_object)
    {
        let rec_keys: BTreeSet<String> = rec_map.keys().cloned().collect();
        let undeclared: Vec<String> = rec_keys.difference(&provides).cloned().collect();
        if !undeclared.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} result_recovery_by_name contains undeclared tool names: {}",
                fmt_py_repr_str(key),
                fmt_py_list(&undeclared)
            )));
        }
        let mut invalid = Map::new();
        for (k, v) in rec_map {
            let valid = matches!(v.as_str(), Some("artifact" | "source" | "none"));
            if !valid {
                invalid.insert(k.clone(), v.clone());
            }
        }
        if !invalid.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} has invalid result recovery policies: {}",
                fmt_py_repr_str(key),
                Value::Object(invalid)
            )));
        }
    }

    if let Some(env_map) = spec
        .get("environment_requirements_by_name")
        .and_then(Value::as_object)
    {
        let env_keys: BTreeSet<String> = env_map.keys().cloned().collect();
        let undeclared: Vec<String> = env_keys.difference(&provides).cloned().collect();
        let mut unknown: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, reqs_val) in env_map {
            let reqs = str_set(Some(reqs_val));
            let bad: Vec<String> = reqs.difference(&env_caps).cloned().collect();
            if reqs.is_empty() || !bad.is_empty() {
                unknown.insert(name.clone(), bad);
            }
        }
        if !undeclared.is_empty() || !unknown.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} environment_requirements_by_name must map declared tool names to known capabilities; undeclared names: {}, unknown or empty requirements: {:?}",
                fmt_py_repr_str(key),
                fmt_py_list(&undeclared),
                unknown
            )));
        }
    }

    // stream_start_by_name validation (Python sends [{name, is_port, key_argument}])
    if let Some(stream_entries) = spec
        .get("stream_start_entries")
        .and_then(Value::as_array)
    {
        if !stream_entries.is_empty() {
            let mut names: BTreeSet<String> = BTreeSet::new();
            let mut ok = source == "builtin";
            for entry in stream_entries {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let is_port = entry
                    .get("is_port")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let key_arg = entry
                    .get("key_argument")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                names.insert(name.to_string());
                if !provides.contains(name)
                    || !write_tools.contains(name)
                    || !is_port
                    || (!idempotent_tools.contains(name) && key_arg.is_empty())
                {
                    ok = false;
                }
            }
            if !ok {
                let sorted: Vec<String> = names.into_iter().collect();
                return Err(ToolsError::value_error(format!(
                    "ToolSpec {} stream_start_by_name must map built-in, declared writes, idempotent or keyed by the port's key_argument, to StreamStartPort: {}",
                    fmt_py_repr_str(key),
                    fmt_py_list(&sorted)
                )));
            }
        }
    }

    if let Some(t_map) = spec.get("timeout_ms_by_name").and_then(Value::as_object) {
        let t_keys: BTreeSet<String> = t_map.keys().cloned().collect();
        let undeclared: Vec<String> = t_keys.difference(&provides).cloned().collect();
        if !undeclared.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} timeout_ms_by_name contains undeclared tool names: {}",
                fmt_py_repr_str(key),
                fmt_py_list(&undeclared)
            )));
        }
        let mut invalid = Map::new();
        for (name, v) in t_map {
            let valid = match v {
                Value::Number(n) => {
                    n.as_i64()
                        .map(|iv| iv >= timeout_min && iv <= timeout_max)
                        .unwrap_or(false)
                }
                _ => false,
            };
            if !valid {
                invalid.insert(name.clone(), v.clone());
            }
        }
        if !invalid.is_empty() {
            return Err(ToolsError::value_error(format!(
                "ToolSpec {} has invalid timeout_ms values (must be int within [{timeout_min}, {timeout_max}]): {}",
                fmt_py_repr_str(key),
                Value::Object(invalid)
            )));
        }
    }

    let non_writes: Vec<String> = confirmation_tools.difference(&write_tools).cloned().collect();
    if !non_writes.is_empty() {
        return Err(ToolsError::value_error(format!(
            "ToolSpec {} confirmation_tools must also be writes: {}",
            fmt_py_repr_str(key),
            fmt_py_list(&non_writes)
        )));
    }
    if !auto_approval_tools.is_subset(&confirmation_tools) {
        return Err(ToolsError::value_error(format!(
            "ToolSpec {} auto_approval_tools must require receipts",
            fmt_py_repr_str(key)
        )));
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut remove_keys: Vec<String> = Vec::new();

    // Name collision check
    let claims = ordinary_claims(spec);
    let mut name_collisions: Vec<(&Value, Vec<String>)> = Vec::new();
    for existing in existing_specs {
        let ex_key = existing.get("key").and_then(Value::as_str).unwrap_or("");
        if ex_key == key {
            continue;
        }
        let ex_claims = ordinary_claims(existing);
        let overlap: Vec<String> = claims.intersection(&ex_claims).cloned().collect();
        if !overlap.is_empty() {
            name_collisions.push((existing, overlap));
        }
    }

    if !name_collisions.is_empty() && source == "plugin" && !host_owned {
        let details: Vec<String> = name_collisions
            .iter()
            .map(|(owner, names)| {
                format!(
                    "{}:{}",
                    owner.get("key").and_then(Value::as_str).unwrap_or(""),
                    fmt_py_list(names)
                )
            })
            .collect();
        warnings.push(format!(
            "[ToolRegistry] plugin {} REFUSED spec key={} — declared tool names already have owners ({})",
            fmt_py_repr_str(if plugin_name.is_empty() { "?" } else { plugin_name }),
            fmt_py_repr_str(key),
            details.join(", ")
        ));
        return Ok(json!({
            "action": "refuse",
            "remove_keys": [],
            "warnings": warnings,
        }));
    }

    if !name_collisions.is_empty() {
        let builtin_collisions: Vec<String> = name_collisions
            .iter()
            .filter(|(owner, _)| {
                owner.get("source").and_then(Value::as_str) == Some("builtin")
                    || owner.get("host_owned").and_then(Value::as_bool).unwrap_or(false)
            })
            .map(|(owner, names)| {
                format!(
                    "{}:{}",
                    owner.get("key").and_then(Value::as_str).unwrap_or(""),
                    fmt_py_list(names)
                )
            })
            .collect();
        if !builtin_collisions.is_empty() {
            return Err(ToolsError::value_error(format!(
                "Built-in ToolSpec {} duplicates core tool names: {}",
                fmt_py_repr_str(key),
                builtin_collisions.join(", ")
            )));
        }
        for (owner, names) in &name_collisions {
            let ex_key = owner.get("key").and_then(Value::as_str).unwrap_or("");
            let ex_plugin = owner.get("plugin_name").and_then(Value::as_str).unwrap_or("");
            warnings.push(format!(
                "[ToolRegistry] built-in spec key={} reclaimed names {}; removing colliding plugin spec key={} (plugin={})",
                fmt_py_repr_str(key),
                fmt_py_list(names),
                fmt_py_repr_str(ex_key),
                fmt_py_repr_str(if ex_plugin.is_empty() { "?" } else { ex_plugin })
            ));
            remove_keys.push(ex_key.to_string());
        }
    }

    // Existing key check
    if let Some(existing) = existing_specs
        .iter()
        .find(|item| item.get("key").and_then(Value::as_str) == Some(key))
    {
        let ex_source = existing.get("source").and_then(Value::as_str).unwrap_or("");
        let ex_host_owned = existing
            .get("host_owned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ex_plugin = existing
            .get("plugin_name")
            .and_then(Value::as_str)
            .unwrap_or("");

        if source == "plugin" {
            if ex_source == "builtin" || ex_host_owned {
                warnings.push(format!(
                    "[ToolRegistry] plugin {} REFUSED spec key={} — that key belongs to a built-in spec",
                    fmt_py_repr_str(if plugin_name.is_empty() { "?" } else { plugin_name }),
                    fmt_py_repr_str(key),
                ));
                return Ok(json!({
                    "action": "refuse",
                    "remove_keys": remove_keys,
                    "warnings": warnings,
                }));
            }
            if ex_plugin != plugin_name && !host_owned {
                warnings.push(format!(
                    "[ToolRegistry] plugin {} REFUSED spec key={} — already provided by plugin {}",
                    fmt_py_repr_str(if plugin_name.is_empty() { "?" } else { plugin_name }),
                    fmt_py_repr_str(key),
                    fmt_py_repr_str(if ex_plugin.is_empty() { "?" } else { ex_plugin }),
                ));
                return Ok(json!({
                    "action": "refuse",
                    "remove_keys": remove_keys,
                    "warnings": warnings,
                }));
            }
        }

        if (source == "builtin" || host_owned) && ex_source == "plugin" && !ex_host_owned {
            replace = true;
            warnings.push(format!(
                "[ToolRegistry] built-in spec key={} reclaimed from plugin {}",
                fmt_py_repr_str(key),
                fmt_py_repr_str(if ex_plugin.is_empty() { "?" } else { ex_plugin }),
            ));
        }

        if replace {
            return Ok(json!({
                "action": "replace",
                "remove_keys": remove_keys,
                "warnings": warnings,
            }));
        }
        warnings.push(format!(
            "[ToolRegistry] duplicate spec key={key} ignored (pass replace=True to override)"
        ));
        return Ok(json!({
            "action": "ignore",
            "remove_keys": remove_keys,
            "warnings": warnings,
        }));
    }

    if phase != "base" && phase != "capability" {
        warnings.push(format!(
            "[ToolRegistry] spec key={key} has unknown phase={}; treating as capability",
            fmt_py_repr_str(phase)
        ));
    }
    if !contextual_tools.is_subset(&provides)
        || contextual_tools.intersection(&compatibility_tools).next().is_some()
    {
        return Err(ToolsError::value_error(
            "contextual tools must be distinct declared names",
        ));
    }
    if !compatibility_tools.is_subset(&provides) {
        return Err(ToolsError::value_error(
            "compatibility_tools must be declared in provides",
        ));
    }
    if let Some(dp_map) = spec
        .get("discovery_policy_by_name")
        .and_then(Value::as_object)
    {
        let dp_keys: BTreeSet<String> = dp_map.keys().cloned().collect();
        if !dp_keys.is_subset(&provides)
            || dp_map
                .values()
                .any(|v| !matches!(v.as_str(), Some("eager" | "searchable")))
        {
            return Err(ToolsError::value_error(
                "invalid per-tool discovery policy",
            ));
        }
    }
    if discovery_policy != "eager" && discovery_policy != "searchable" {
        return Err(ToolsError::value_error(format!(
            "ToolSpec {} discovery_policy must be eager or searchable",
            fmt_py_repr_str(key)
        )));
    }

    Ok(json!({
        "action": "append",
        "remove_keys": remove_keys,
        "warnings": warnings,
    }))
}

/// Validate `toolSpecAllowlist` / `toolSpecDenylist` against registered specs.
pub fn validate_spec_selection(payload: &Value) -> ToolsResult<Value> {
    let specs = payload
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let cfg = payload
        .get("cfg")
        .and_then(Value::as_object);
    let Some(cfg) = cfg else {
        return Ok(Value::Null);
    };
    let keys: HashSet<&str> = specs
        .iter()
        .filter_map(|s| s.get("key").and_then(Value::as_str))
        .collect();

    for field_name in ["toolSpecAllowlist", "toolSpecDenylist"] {
        let Some(values) = cfg.get(field_name) else {
            continue;
        };
        if values.is_null() && field_name == "toolSpecAllowlist" {
            continue;
        }
        let Some(arr) = values.as_array() else {
            return Err(ToolsError::value_error(format!(
                "{field_name} must be a list of nonblank registered ToolSpec keys."
            )));
        };
        let mut unknown: HashSet<String> = HashSet::new();
        for v in arr {
            let Some(s) = v.as_str() else {
                return Err(ToolsError::value_error(format!(
                    "{field_name} must be a list of nonblank registered ToolSpec keys."
                )));
            };
            if s.trim().is_empty() {
                return Err(ToolsError::value_error(format!(
                    "{field_name} must be a list of nonblank registered ToolSpec keys."
                )));
            }
            if !keys.contains(s) {
                unknown.insert(s.to_string());
            }
        }
        if !unknown.is_empty() {
            let mut hints: BTreeSet<String> = BTreeSet::new();
            for spec in specs {
                let skey = spec.get("key").and_then(Value::as_str).unwrap_or("");
                if let Some(provs) = spec.get("provides").and_then(Value::as_array) {
                    for p in provs {
                        if let Some(name) = p.as_str() {
                            if unknown.contains(name) {
                                hints.insert(format!("{name} uses registry key {skey}"));
                            }
                        }
                    }
                }
            }
            let top: Vec<String> = hints.into_iter().take(5).collect();
            let suffix = if top.is_empty() {
                String::new()
            } else {
                format!(" {}.", top.join("; "))
            };
            return Err(ToolsError::value_error(format!(
                "{field_name} contains unknown ToolSpec keys. Select registered tool groups, not function names.{suffix}"
            )));
        }
    }
    Ok(Value::Null)
}

/// Resolve registered effect-recovery policy for a tool name.
pub fn declared_effect_recovery(payload: &Value) -> Value {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let default = payload.get("default").cloned().unwrap_or_else(|| json!("reconcile"));
    let specs = payload
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for spec in specs {
        let provides = str_set(spec.get("provides"));
        if !provides.contains(tool_name) {
            continue;
        }
        if let Some(contracts) = spec.get("contract_recoveries").and_then(Value::as_object) {
            if let Some(rec) = contracts.get(tool_name) {
                return rec.clone();
            }
        }
        if str_set(spec.get("idempotent_tools")).contains(tool_name) {
            return json!("idempotent");
        }
        let is_write = str_set(spec.get("write_tools")).contains(tool_name);
        let is_mcp = spec.get("key").and_then(Value::as_str) == Some("mcp")
            && !str_set(spec.get("compatibility_tools")).contains(tool_name);
        if is_write || is_mcp {
            return json!("reconcile");
        }
        return json!("read_only");
    }
    default
}

/// Explain dormant bundled optional plugins matching a Tool Search query/namespace.
pub fn bundled_plugin_search_availability(payload: &Value) -> ToolsResult<Value> {
    let aliases_val = bundled_discovery_aliases()?;
    let aliases_map = aliases_val.as_object();
    let specs = payload
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let enabled_all = payload.get("enabled").map(Value::is_null).unwrap_or(true);
    let enabled: HashSet<String> = if enabled_all {
        HashSet::new()
    } else {
        payload
            .get("enabled")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let usable: HashSet<String> = payload
        .get("usable_tool_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let named_namespace = payload
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let normalized_query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();

    let mut plugin_order: Vec<String> = Vec::new();
    let mut matched_by_plugin: HashMap<String, Vec<String>> = HashMap::new();
    let mut gate_by_plugin: HashMap<String, String> = HashMap::new();

    for spec in specs {
        if spec.get("source").and_then(Value::as_str) != Some("plugin") {
            continue;
        }
        let plugin = spec
            .get("plugin_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if plugin.is_empty() {
            continue;
        }
        if enabled_all || enabled.contains(plugin) {
            continue;
        }
        gate_by_plugin.entry(plugin.to_string()).or_insert_with(|| {
            let g = spec.get("gate").and_then(Value::as_str).unwrap_or("");
            if g.is_empty() {
                format!("config.plugins: {plugin}")
            } else {
                g.to_string()
            }
        });
        let mut provs: Vec<String> = str_set(spec.get("provides")).into_iter().collect();
        provs.sort();
        for name in provs {
            let folded = name.to_lowercase();
            if usable.contains(&folded) {
                continue;
            }
            let mut candidates = vec![folded];
            if let Some(extra) = aliases_map
                .and_then(|m| m.get(&name))
                .and_then(Value::as_array)
            {
                for item in extra {
                    if let Some(s) = item.as_str() {
                        candidates.push(s.to_lowercase());
                    }
                }
            }
            let hit = named_namespace == plugin.to_lowercase()
                || candidates
                    .iter()
                    .any(|alias| !alias.is_empty() && normalized_query.contains(alias.as_str()));
            if hit {
                if !matched_by_plugin.contains_key(plugin) {
                    plugin_order.push(plugin.to_string());
                }
                matched_by_plugin
                    .entry(plugin.to_string())
                    .or_default()
                    .push(name);
            }
        }
    }

    let mut evidence: Vec<Value> = Vec::new();
    for plugin in plugin_order {
        let Some(matched) = matched_by_plugin.get(&plugin) else {
            continue;
        };
        let gate = gate_by_plugin
            .get(&plugin)
            .cloned()
            .unwrap_or_else(|| format!("config.plugins: {plugin}"));
        let joined = matched.join(", ");
        evidence.push(json!({
            "capability": "bundled_plugin",
            "namespace": plugin,
            "plugin": plugin,
            "available": false,
            "reason_code": "bundled_plugin_not_enabled",
            "tool_name": matched[0],
            "matched_tools": matched,
            "message": format!(
                "{joined} belongs to the bundled optional '{plugin}' capability, which is not enabled for this deployment. Its tools exist but are excluded from this task's catalog by the plugin allow-list."
            ),
            "recovery_hint": format!(
                "Ask the user to enable it (gate: {gate}). A dedicated deployment adds '{plugin}' to TOFU_DEFAULT_TOOL_PLUGINS and restarts the server; an /api/v1/agent/run caller can instead pass config.plugins=['{plugin}'] (or '*') for one request. Do not repeat this search until the user confirms the change."
            ),
        }));
    }
    Ok(Value::Array(evidence))
}

fn parse_mcp_server_namespace(name: &str) -> Option<String> {
    let rest = name.strip_prefix("mcp__")?;
    let idx = rest.find("__")?;
    let server = rest[..idx].trim();
    if server.is_empty() {
        None
    } else {
        Some(server.to_lowercase())
    }
}

/// Validate one spec's contribution, filter saved-conversation & environment
/// unavailable tools, and compute all catalog metadata + V2 search documents.
pub fn plan_spec_contribution(payload: &Value) -> ToolsResult<Value> {
    let spec = payload
        .get("spec")
        .ok_or_else(|| ToolsError::value_error("missing spec"))?;
    let spec_key = spec.get("key").and_then(Value::as_str).unwrap_or("");
    let category = spec.get("category").and_then(Value::as_str).unwrap_or("");
    let description = spec.get("description").and_then(Value::as_str).unwrap_or("");
    let discovery_policy = spec
        .get("discovery_policy")
        .and_then(Value::as_str)
        .unwrap_or("eager");
    let script_safe = spec
        .get("script_safe")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pin_on_exposure = spec
        .get("pin_on_exposure")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let write_tools = str_set(spec.get("write_tools"));
    let idempotent_tools = str_set(spec.get("idempotent_tools"));
    let programmatic_tools = str_set(spec.get("programmatic_tools"));
    let direct_wire_tools = str_set(spec.get("direct_wire_tools"));
    let saved_conv_tools = str_set(spec.get("saved_conversation_tools"));
    let compat_tools = str_set(spec.get("compatibility_tools"));
    let dp_by_name = spec
        .get("discovery_policy_by_name")
        .and_then(Value::as_object);
    let search_hints = spec.get("search_hints").and_then(Value::as_object);
    let result_recovery = spec
        .get("result_recovery_by_name")
        .and_then(Value::as_object);
    let env_reqs = spec
        .get("environment_requirements_by_name")
        .and_then(Value::as_object);

    let exposed = payload
        .get("exposed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let execution_scope = payload
        .get("execution_scope")
        .and_then(Value::as_str)
        .unwrap_or("available");
    let no_saved_conversation = payload
        .get("no_saved_conversation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let env_unavailable: HashSet<String> = payload
        .get("env_unavailable")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut runtime_owner: HashMap<String, String> = payload
        .get("runtime_owner")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut executable_names: HashSet<String> = payload
        .get("executable_tool_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut warnings: Vec<String> = Vec::new();
    let mut env_withheld: Vec<Value> = Vec::new();

    let validate_list = |items: &[Value],
                         owner_map: &mut HashMap<String, String>,
                         warns: &mut Vec<String>|
     -> Vec<Value> {
        let mut valid = Vec::new();
        let mut seen_here: HashSet<String> = HashSet::new();
        for tool in items {
            let name = tool_schema_name(tool);
            if name.is_empty() {
                warns.push(format!(
                    "[ToolRegistry] spec key={spec_key} returned a schema without a function name; dropping it"
                ));
                continue;
            }
            if !seen_here.insert(name.clone()) {
                warns.push(format!(
                    "[ToolRegistry] spec key={spec_key} returned duplicate schema {}; dropping the duplicate",
                    fmt_py_repr_str(&name)
                ));
                continue;
            }
            if let Some(owner_key) = owner_map.get(&name) {
                if owner_key != spec_key {
                    warns.push(format!(
                        "[ToolRegistry] spec key={spec_key} tried to contribute tool {} owned by spec key={owner_key}; dropping the conflicting schema",
                        fmt_py_repr_str(&name)
                    ));
                    continue;
                }
            }
            owner_map.insert(name, spec_key.to_string());
            valid.push(tool.clone());
        }
        valid
    };

    let raw_contributed = payload
        .get("contributed")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut contributed = validate_list(raw_contributed, &mut runtime_owner, &mut warnings);

    // Filter saved_conversation_tools
    if no_saved_conversation && !saved_conv_tools.is_empty() {
        contributed.retain(|t| !saved_conv_tools.contains(&tool_schema_name(t)));
    }

    // Filter environment unavailable tools
    if let Some(reqs_map) = env_reqs {
        if !reqs_map.is_empty() {
            let mut kept = Vec::with_capacity(contributed.len());
            for tool in contributed {
                let name = tool_schema_name(&tool);
                let missing: Vec<String> = reqs_map
                    .get(&name)
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|cap| env_unavailable.contains(*cap))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if !missing.is_empty() {
                    env_withheld.push(json!({"name": name, "missing": missing}));
                    continue;
                }
                kept.push(tool);
            }
            contributed = kept;
        }
    }

    let authority: Vec<Value> = if spec_key == "mcp" {
        if let Some(mcp_allowed) = payload.get("mcp_allowed_catalog").and_then(Value::as_array) {
            validate_list(mcp_allowed, &mut runtime_owner, &mut warnings)
        } else {
            contributed.clone()
        }
    } else {
        contributed.clone()
    };

    let namespace_raw = if !category.is_empty() {
        category
    } else if !spec_key.is_empty() {
        spec_key
    } else {
        "general"
    };
    let namespace = namespace_raw.trim().to_lowercase();
    let pin = exposed && pin_on_exposure;

    let mcp_read_only = payload.get("mcp_read_only").and_then(Value::as_object);
    let mcp_search_text = payload.get("mcp_search_text").and_then(Value::as_object);
    let native_contract_docs = payload
        .get("native_contract_docs")
        .and_then(Value::as_object);
    let custom_contracts = payload.get("custom_contracts").and_then(Value::as_object);

    let mut append_catalog: Vec<Value> = Vec::new();
    let mut direct_wire_add: Vec<String> = Vec::new();
    let mut discovery_updates = Map::new();
    let mut script_safe_updates = Map::new();
    let mut namespace_updates = Map::new();
    let mut search_text_updates = Map::new();
    let mut contract_doc_updates = Map::new();
    let mut frontend_selected_add: Vec<String> = Vec::new();
    let mut contract_warnings: Vec<String> = Vec::new();

    for tool in &authority {
        let name = tool_schema_name(tool);
        if name.is_empty() {
            continue;
        }
        if execution_scope == "selected_only" && !exposed {
            continue;
        }
        if executable_names.insert(name.clone()) {
            append_catalog.push(tool.clone());
        }
        if direct_wire_tools.contains(&name) {
            direct_wire_add.push(name.clone());
        }
        let pol = if exposed {
            dp_by_name
                .and_then(|m| m.get(&name))
                .and_then(Value::as_str)
                .unwrap_or(discovery_policy)
        } else {
            "searchable"
        };
        discovery_updates.insert(name.clone(), Value::String(pol.to_string()));
        script_safe_updates.insert(name.clone(), Value::Bool(script_safe));

        let mut tool_ns = namespace.clone();
        if spec_key == "mcp" {
            if let Some(parsed_server) = parse_mcp_server_namespace(&name) {
                tool_ns = parsed_server;
            }
        }
        namespace_updates.insert(name.clone(), Value::String(tool_ns));

        let mut search_parts: Vec<String> = Vec::new();
        for part in [
            spec_key,
            category,
            description,
            search_hints
                .and_then(|m| m.get(&name))
                .and_then(Value::as_str)
                .unwrap_or(""),
        ] {
            if !part.is_empty() {
                search_parts.push(part.to_string());
            }
        }
        if spec_key == "mcp" {
            if let Some(extra) = mcp_search_text
                .and_then(|m| m.get(&name))
                .and_then(Value::as_str)
            {
                if !extra.is_empty() {
                    search_parts.push(extra.to_string());
                }
            }
        }
        let mut search_text = search_parts.join(" ");

        let doc_res: Result<Value, String> = if let Some(native_doc) =
            native_contract_docs.and_then(|m| m.get(&name))
        {
            Ok(native_doc.clone())
        } else {
            let mut is_write = write_tools.contains(&name);
            let mut is_idempotent = idempotent_tools.contains(&name);
            if spec_key == "mcp" && !compat_tools.contains(&name) {
                is_write = mcp_read_only
                    .and_then(|m| m.get(&name))
                    .and_then(Value::as_bool)
                    != Some(true);
                is_idempotent = false;
            }
            let permission = if is_write { "write" } else { "read" };
            let idempotency = if is_idempotent {
                "idempotent"
            } else if is_write {
                "non_idempotent"
            } else {
                "read_only"
            };
            let recovery = result_recovery
                .and_then(|m| m.get(&name))
                .and_then(Value::as_str)
                .unwrap_or("artifact");
            adapt_legacy_search_document(
                tool,
                &namespace,
                &search_parts,
                permission,
                idempotency,
                programmatic_tools.contains(&name),
                recovery,
                None,
                None,
            )
            .map_err(|e| e.to_string())
        };

        match doc_res {
            Ok(mut doc) => {
                if spec_key == "custom" {
                    if let Some(custom_doc) = custom_contracts.and_then(|m| m.get(&name)) {
                        doc = custom_doc.clone();
                    }
                }
                let help = doc.get("help").and_then(Value::as_str).unwrap_or("");
                let aliases_joined = doc
                    .get("aliases")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let mut combined = Vec::new();
                if !search_text.is_empty() {
                    combined.push(search_text);
                }
                if !help.is_empty() {
                    combined.push(help.to_string());
                }
                if !aliases_joined.is_empty() {
                    combined.push(aliases_joined);
                }
                search_text = combined.join(" ");
                contract_doc_updates.insert(name.clone(), doc);
            }
            Err(err) => {
                contract_warnings.push(format!(
                    "[ToolRegistry] v2 contract compile failed for {name}: {err}"
                ));
            }
        }
        search_text_updates.insert(name.clone(), Value::String(search_text));

        if pin {
            frontend_selected_add.push(name);
        }
    }

    Ok(json!({
        "contributed": contributed,
        "runtime_owner": runtime_owner,
        "append_catalog": append_catalog,
        "direct_wire_add": direct_wire_add,
        "discovery_updates": discovery_updates,
        "script_safe_updates": script_safe_updates,
        "namespace_updates": namespace_updates,
        "search_text_updates": search_text_updates,
        "contract_doc_updates": contract_doc_updates,
        "frontend_selected_add": frontend_selected_add,
        "warnings": warnings,
        "contract_warnings": contract_warnings,
        "env_withheld": env_withheld,
    }))
}

fn schema_desc(schema: &Value) -> String {
    if let Some(fn_obj) = schema.get("function").and_then(Value::as_object) {
        fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        schema
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

fn required_params(schema: &Value) -> Vec<String> {
    schema
        .get("function")
        .and_then(|f| f.get("parameters"))
        .and_then(|p| p.get("required"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Build grouped inventory families and totals from collected spec contributions.
pub fn build_tool_inventory_rows(payload: &Value) -> ToolsResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let bound: HashSet<String> = str_set(payload.get("bound_names")).into_iter().collect();
    let writes: HashSet<String> = str_set(payload.get("write_names")).into_iter().collect();
    let mcp_rows = payload
        .get("mcp_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mcp_servers = payload
        .get("mcp_servers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut group_order: Vec<String> = Vec::new();
    let mut group_families: HashMap<String, Vec<Value>> = HashMap::new();
    let mut total_tools: usize = 0;
    let mut active_tools: usize = 0;

    for entry in entries {
        let key = entry.get("key").and_then(Value::as_str).unwrap_or("");
        let cat = entry.get("category").and_then(Value::as_str).unwrap_or("");
        let gid = if cat.is_empty() { "other" } else { cat };
        let provides = str_set(entry.get("provides"));
        let compat = str_set(entry.get("compatibility_tools"));
        let contextual = str_set(entry.get("contextual_tools"));
        let write_tools = str_set(entry.get("write_tools"));
        let confirmation = str_set(entry.get("confirmation_tools"));
        let auto_approval = str_set(entry.get("auto_approval_tools"));
        let has_handler = entry
            .get("has_handler")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let catalog_active_only = entry
            .get("catalog_active_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut gate_state = entry
            .get("gate_state")
            .and_then(Value::as_str)
            .unwrap_or("on")
            .to_string();
        let mut gate_reason = entry
            .get("gate_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let schemas = entry
            .get("schemas")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut tools: Vec<Value> = Vec::new();
        let mut built_names: HashSet<String> = HashSet::new();
        for schema in schemas {
            if !schema.is_object() {
                continue;
            }
            let name = tool_schema_name(schema);
            if name.is_empty() {
                continue;
            }
            let desc: String = schema_desc(schema).chars().take(300).collect();
            tools.push(json!({
                "name": name,
                "description": desc,
                "required": required_params(schema),
                "write": writes.contains(&name) || write_tools.contains(&name),
                "confirmation_required": confirmation.contains(&name) && !auto_approval.contains(&name),
                "handler": bound.contains(&name) || has_handler,
                "enabled": gate_state == "on",
            }));
            built_names.insert(name);
        }

        if gate_state == "on" && tools.is_empty() {
            gate_state = "off".to_string();
            gate_reason = "gate_closed".to_string();
        }

        if !catalog_active_only {
            for name in provides.iter() {
                if built_names.contains(name) {
                    continue;
                }
                tools.push(json!({
                    "name": name,
                    "description": "",
                    "required": [],
                    "write": writes.contains(name) || write_tools.contains(name),
                    "confirmation_required": confirmation.contains(name) && !auto_approval.contains(name),
                    "handler": bound.contains(name),
                    "enabled": false,
                }));
            }
        }

        let declared: Vec<String> = provides.difference(&compat).cloned().collect();
        let mut family = Map::new();
        family.insert("key".into(), json!(key));
        family.insert("phase".into(), entry.get("phase").cloned().unwrap_or(json!("")));
        family.insert("source".into(), entry.get("source").cloned().unwrap_or(json!("builtin")));
        family.insert("plugin_name".into(), entry.get("plugin_name").cloned().unwrap_or(json!("")));
        family.insert("description".into(), entry.get("description").cloned().unwrap_or(json!("")));
        family.insert("gate".into(), entry.get("gate").cloned().unwrap_or(json!("")));
        family.insert("declared".into(), json!(declared));
        family.insert("compatibility_tools".into(), json!(compat.into_iter().collect::<Vec<_>>()));
        family.insert("contextual_tools".into(), json!(contextual.into_iter().collect::<Vec<_>>()));

        let mut family_mcp_tools: Vec<Value> = Vec::new();
        if key == "mcp" {
            family_mcp_tools = mcp_rows.clone();
            family.insert("mcp_servers".into(), Value::Array(mcp_servers.clone()));
            let mcp_names: HashSet<String> = family_mcp_tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
                .collect();
            if !mcp_names.is_empty() {
                tools.retain(|t| {
                    !t.get("name")
                        .and_then(Value::as_str)
                        .map(|n| mcp_names.contains(n))
                        .unwrap_or(false)
                });
            }
            if !family_mcp_tools.is_empty() && gate_state == "off" {
                gate_state = "standby".to_string();
                gate_reason = "no_server_connected".to_string();
            }
        }

        let n_active = tools
            .iter()
            .filter(|t| t.get("enabled").and_then(Value::as_bool).unwrap_or(false))
            .count()
            + family_mcp_tools
                .iter()
                .filter(|t| t.get("enabled").and_then(Value::as_bool).unwrap_or(false))
                .count();
        let n_total = tools.len() + family_mcp_tools.len();
        if catalog_active_only && n_total == 0 {
            continue;
        }

        family.insert("gate_state".into(), json!(gate_state));
        family.insert("gate_reason".into(), json!(gate_reason));
        family.insert("tools".into(), Value::Array(tools));
        family.insert("mcp_tools".into(), Value::Array(family_mcp_tools));
        family.insert("counts".into(), json!({"active": n_active, "total": n_total}));

        total_tools += n_total;
        active_tools += n_active;
        if !group_families.contains_key(gid) {
            group_order.push(gid.to_string());
        }
        group_families
            .entry(gid.to_string())
            .or_default()
            .push(Value::Object(family));
    }

    group_order.sort();
    let groups: Vec<Value> = group_order
        .into_iter()
        .map(|gid| {
            let fams = group_families.remove(&gid).unwrap_or_default();
            json!({"id": gid, "families": fams})
        })
        .collect();

    Ok(json!({
        "groups": groups,
        "total_tools": total_tools,
        "active_tools": active_tools,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_builtin_and_optional_catalogs() {
        let builtins = builtin_specs_catalog().unwrap();
        assert!(builtins.as_array().unwrap().len() >= 30);
        let optionals = optional_specs_catalog().unwrap();
        assert_eq!(optionals.as_array().unwrap().len(), 8);
    }

    #[test]
    fn validates_spec_selection_hints() {
        let specs = json!([{"key": "search", "provides": ["web_search"]}]);
        let err = validate_spec_selection(&json!({
            "specs": specs,
            "cfg": {"toolSpecAllowlist": ["web_search"]},
        }))
        .unwrap_err();
        assert!(err.to_string().contains("web_search uses registry key search"));
    }

    #[test]
    fn bundled_plugin_availability_matches_alias() {
        let specs = json!([{
            "key": "produce",
            "source": "plugin",
            "plugin_name": "production",
            "provides": ["produce_slides"],
            "gate": "config.plugins: production",
        }]);
        let rows = bundled_plugin_search_availability(&json!({
            "specs": specs,
            "enabled": [],
            "query": "make a ppt",
            "namespace": "",
            "usable_tool_names": [],
        }))
        .unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["plugin"], "production");
    }
}
