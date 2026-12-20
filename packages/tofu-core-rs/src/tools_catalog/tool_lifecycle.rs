//! Pure-Rust prefix-preserving tool lifecycle engine:
//! - Canonical conversation-level `disabledTools` normalization and matching
//!   (exact tool names, MCP server wildcards `mcp__<server>__*`, and
//!   namespace/family wildcards `namespace:<ns>`).
//! - Prefix-preserving wire freeze reconciliation (`reconcile_tool_lifecycle`):
//!   on an active conversation with a frozen wire baseline, deleting/disabling a
//!   tool or toggling Plan Mode NEVER shrinks or reorders the top-level `tools`
//!   array (soft revocation on wire, hard revocation in `executable_catalog`),
//!   and adding a new tool keeps it off the top-level wire behind
//!   `search_tools`/`execute` whenever the gateway is already present.
//! - Deterministic `tool_catalog_delta` computation (`compute_tool_catalog_delta`)
//!   that strictly upholds the 2026-11-13 MCP search-only invariant (never leaks
//!   unsearched MCP catalogs and never emits on Turn 1).
//! - Search availability diagnostics for explicitly disabled tools
//!   (`disabled_tool_search_availability`).
//! - Compact durable `_toolWireBaseline` validation and construction with
//!   explicit `(ownerUserId, conversationId)` ownership and compaction-invariant
//!   carry-forward (a changed `compactionBoundary` re-tags the frozen baseline
//!   instead of discarding it, so the wire `tools` prefix survives compaction).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::tools_catalog::contracts::tool_schema_name;

fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with("mcp__")
}

pub const TOOL_WIRE_BASELINE_VERSION: i64 = 1;
pub const MAX_DISABLED_TOOL_RULES: usize = 512;
pub const MAX_DISABLED_RULE_CHARS: usize = 160;
pub const MAX_BASELINE_WIRE_NAMES: usize = 256;
pub const MAX_BASELINE_EXECUTABLE_NAMES: usize = 2048;
pub const MAX_DELTA_SHOWN_PER_SECTION: usize = 24;

const PROTECTED_GATEWAY_TOOLS: &[&str] = &[
    "search_tools",
    "execute",
    "execute_tools",
    "execute_program",
];

/// Return true if `name` is an internal discovery/execution gateway that cannot
/// be disabled by user-level `disabledTools` entries.
pub fn is_protected_gateway_tool(name: &str) -> bool {
    PROTECTED_GATEWAY_TOOLS.contains(&name)
}

fn is_valid_rule_token(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_DISABLED_RULE_CHARS {
        return false;
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if let Some(ns) = raw.strip_prefix("namespace:") {
        return !ns.is_empty()
            && ns
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    }
    if let Some(prefix) = raw.strip_suffix("__*") {
        if let Some(server) = prefix.strip_prefix("mcp__") {
            return !server.is_empty()
                && server
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
        }
        return false;
    }
    !raw.contains('*') && !raw.contains(':')
}

/// Normalize a raw `disabledTools` JSON value into a canonical, sorted,
/// deduplicated, bounded list of valid rules. Protected gateway meta-tools are
/// never admitted.
pub fn normalize_disabled_tools(raw: &Value) -> Vec<String> {
    let Some(arr) = raw.as_array() else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            continue;
        };
        let trimmed = s.trim();
        if !is_valid_rule_token(trimmed) {
            continue;
        }
        let canonical = if let Some(ns) = trimmed.strip_prefix("namespace:") {
            format!("namespace:{}", ns.to_ascii_lowercase())
        } else {
            trimmed.to_owned()
        };
        if is_protected_gateway_tool(&canonical) {
            continue;
        }
        set.insert(canonical);
        if set.len() >= MAX_DISABLED_TOOL_RULES {
            break;
        }
    }
    set.into_iter().collect()
}

/// Return the first canonical rule in `disabled` that disables `name` (with
/// optional canonical `namespace`), or `None` if allowed.
pub fn matching_disabled_rule(name: &str, namespace: &str, disabled: &[String]) -> Option<String> {
    let clean_name = name.trim();
    if clean_name.is_empty() || is_protected_gateway_tool(clean_name) || disabled.is_empty() {
        return None;
    }
    let clean_ns = namespace.trim();
    let derived_mcp_server = clean_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map(|(server, _)| server)
        .unwrap_or("");

    // Exact match wins first for deterministic diagnostics.
    for rule in disabled {
        if rule == clean_name {
            return Some(rule.clone());
        }
    }
    for rule in disabled {
        if let Some(prefix) = rule.strip_suffix('*') {
            if prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && clean_name.starts_with(prefix)
            {
                return Some(rule.clone());
            }
        }
    }
    for rule in disabled {
        if let Some(ns) = rule.strip_prefix("namespace:") {
            if (!clean_ns.is_empty() && clean_ns.eq_ignore_ascii_case(ns))
                || (!derived_mcp_server.is_empty() && derived_mcp_server.eq_ignore_ascii_case(ns))
                || (ns == "mcp" && is_mcp_tool_name(clean_name))
            {
                return Some(rule.clone());
            }
        }
    }
    None
}

pub fn is_tool_disabled(name: &str, namespace: &str, disabled: &[String]) -> bool {
    matching_disabled_rule(name, namespace, disabled).is_some()
}

fn value_string_vec(val: Option<&Value>, max_len: usize) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len().min(max_len));
    let mut seen = HashSet::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            continue;
        };
        let t = s.trim();
        if t.is_empty() || t.len() > MAX_DISABLED_RULE_CHARS {
            continue;
        }
        if seen.insert(t.to_owned()) {
            out.push(t.to_owned());
            if out.len() >= max_len {
                break;
            }
        }
    }
    out
}

fn string_map(val: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_owned());
        }
    }
    out
}

fn schema_index_by_name(tools: &[Value]) -> HashMap<String, Value> {
    let mut map = HashMap::with_capacity(tools.len());
    for tool in tools {
        let name = tool_schema_name(tool);
        if !name.is_empty() {
            map.entry(name).or_insert_with(|| tool.clone());
        }
    }
    map
}

/// Validate an existing private `_toolWireBaseline` slot against explicit owner
/// and conversation identity, carrying it forward across compaction boundaries.
/// Returns `None` on absence, ownership/fork/reset mismatch, or malformed shape.
///
/// A changed `compactionBoundary` (Layer-2 compaction) never discards the
/// frozen wire baseline: the validated slot is re-tagged to the current
/// boundary so the provider-visible `tools` array stays byte-identical across
/// compaction (the message history after the tools/system header is what
/// compaction rewrites).
///
/// `None` is returned only when the slot cannot belong to this conversation
/// (version/owner/conversation mismatch, malformed shape, or the defensive
/// `reset: true` marker — no writer sets that marker today). No code path
/// deletes a stored baseline row: a fresh baseline is built and stored only
/// when no valid slot exists for the current `u{owner}:{conversationId}` key
/// (e.g. a new conversation or fork with a new `conversationId`, which reads a
/// different key rather than garbage-collecting the old row).
pub fn validate_tool_wire_baseline(
    slot: &Value,
    owner_user_id: i64,
    conversation_id: &str,
    compaction_boundary: &str,
) -> Option<Value> {
    let obj = slot.as_object()?;
    if obj.get("version").and_then(Value::as_i64) != Some(TOOL_WIRE_BASELINE_VERSION) {
        return None;
    }
    if owner_user_id < 1 || conversation_id.trim().is_empty() {
        return None;
    }
    if obj.get("ownerUserId").and_then(Value::as_i64) != Some(owner_user_id) {
        return None;
    }
    if obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id.trim()) {
        return None;
    }
    if obj.get("reset").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let wire_names = value_string_vec(obj.get("wireNames"), MAX_BASELINE_WIRE_NAMES);
    let executable_names =
        value_string_vec(obj.get("executableNames"), MAX_BASELINE_EXECUTABLE_NAMES);
    let disabled_tools = normalize_disabled_tools(obj.get("disabledTools").unwrap_or(&Value::Null));
    let plan_mode = obj
        .get("planMode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_gateway = obj
        .get("hasGateway")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            wire_names.iter().any(|n| n == "search_tools")
                && wire_names
                    .iter()
                    .any(|n| n == "execute" || n == "execute_tools")
        });
    Some(json!({
        "version": TOOL_WIRE_BASELINE_VERSION,
        "ownerUserId": owner_user_id,
        "conversationId": conversation_id.trim(),
        "compactionBoundary": compaction_boundary,
        "wireNames": wire_names,
        "executableNames": executable_names,
        "disabledTools": disabled_tools,
        "planMode": plan_mode,
        "hasGateway": has_gateway,
    }))
}

/// Construct a canonical compact `_toolWireBaseline` slot for persistence.
pub fn build_tool_wire_baseline(
    owner_user_id: i64,
    conversation_id: &str,
    compaction_boundary: &str,
    wire_names: &[String],
    executable_names: &[String],
    disabled_tools: &[String],
    plan_mode: bool,
) -> Value {
    let mut clean_wire = Vec::new();
    let mut seen_wire = HashSet::new();
    for name in wire_names {
        let t = name.trim();
        if t.is_empty() || t.len() > MAX_DISABLED_RULE_CHARS || is_mcp_tool_name(t) {
            continue;
        }
        if seen_wire.insert(t.to_owned()) {
            clean_wire.push(t.to_owned());
            if clean_wire.len() >= MAX_BASELINE_WIRE_NAMES {
                break;
            }
        }
    }
    let mut clean_exec: BTreeSet<String> = BTreeSet::new();
    for name in executable_names {
        let t = name.trim();
        if t.is_empty() || t.len() > MAX_DISABLED_RULE_CHARS {
            continue;
        }
        clean_exec.insert(t.to_owned());
        if clean_exec.len() >= MAX_BASELINE_EXECUTABLE_NAMES {
            break;
        }
    }
    let has_gateway = clean_wire.iter().any(|n| n == "search_tools")
        && clean_wire
            .iter()
            .any(|n| n == "execute" || n == "execute_tools");
    let clean_disabled = normalize_disabled_tools(&json!(disabled_tools));
    json!({
        "version": TOOL_WIRE_BASELINE_VERSION,
        "ownerUserId": owner_user_id,
        "conversationId": conversation_id.trim(),
        "compactionBoundary": compaction_boundary,
        "wireNames": clean_wire,
        "executableNames": clean_exec.into_iter().collect::<Vec<_>>(),
        "disabledTools": clean_disabled,
        "planMode": plan_mode,
        "hasGateway": has_gateway,
    })
}

/// Reconcile a turn's assembled tool surface against conversation `disabledTools`,
/// `planMode`, and any frozen `previous_wire_names` from earlier turns of the
/// same conversation (carried across compaction boundaries).
///
/// Guarantees:
/// - `executable_catalog` NEVER contains a disabled or Plan-Mode-banned tool.
/// - When `previous_wire_names` is present (Turn 2+ of an active conversation),
///   existing wire tools are NEVER dropped or reordered on tool deletion or
///   Plan Mode toggle (soft revocation on wire, zero prefix invalidation).
/// - When `previous_wire_names` is present and `previous_wire_has_gateway` is
///   true, newly added non-required tools stay off the top-level wire and are
///   marked `searchable` (deferred behind `search_tools`/`execute`), so
///   mid-conversation tool addition also causes zero prefix invalidation.
/// - MCP tools NEVER enter `wire_tools` under any condition (2026-11-13).
pub fn reconcile_tool_lifecycle(payload: &Value) -> Value {
    let authority_catalog = payload
        .get("authority_catalog")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let candidate_wire_tools = payload
        .get("candidate_wire_tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let namespace_by_name = string_map(payload.get("namespace_by_name"));
    let mut discovery_policy_by_name = string_map(payload.get("discovery_policy_by_name"));
    let disabled_tools =
        normalize_disabled_tools(payload.get("disabled_tools").unwrap_or(&Value::Null));
    let plan_mode = payload
        .get("plan_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let plan_mode_banned: HashSet<String> = payload
        .get("plan_mode_banned_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let plan_mode_restricted: HashMap<String, Value> = payload
        .get("plan_mode_restricted_schemas")
        .and_then(Value::as_object)
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let required_direct: HashSet<String> = payload
        .get("required_direct_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let search_gateway_active = payload
        .get("search_gateway_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_wire_names: Option<Vec<String>> = payload
        .get("previous_wire_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    let previous_wire_has_gateway = payload
        .get("previous_wire_has_gateway")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            previous_wire_names.as_ref().is_some_and(|names| {
                names.iter().any(|n| n == "search_tools")
                    && names.iter().any(|n| n == "execute" || n == "execute_tools")
            })
        });

    let candidate_by_name = schema_index_by_name(&candidate_wire_tools);
    let authority_by_name = schema_index_by_name(&authority_catalog);

    // 1. Authoritative filtering: executable_catalog strictly excludes disabled
    //    tools and Plan-Mode banned tools.
    let mut executable_catalog: Vec<Value> = Vec::with_capacity(authority_catalog.len());
    let mut executable_names: HashSet<String> = HashSet::with_capacity(authority_catalog.len());
    let mut disabled_catalog_names: BTreeSet<String> = BTreeSet::new();
    let mut plan_blocked_names: BTreeSet<String> = BTreeSet::new();
    let mut disabled_rule_by_name: BTreeMap<String, String> = BTreeMap::new();

    for tool in &authority_catalog {
        let name = tool_schema_name(tool);
        if name.is_empty() {
            continue;
        }
        let ns = namespace_by_name
            .get(&name)
            .map(String::as_str)
            .unwrap_or("");
        if let Some(rule) = matching_disabled_rule(&name, ns, &disabled_tools) {
            disabled_catalog_names.insert(name.clone());
            disabled_rule_by_name.insert(name, rule);
            continue;
        }
        if plan_mode && plan_mode_banned.contains(&name) {
            plan_blocked_names.insert(name);
            continue;
        }
        let effective = if plan_mode {
            plan_mode_restricted
                .get(&name)
                .cloned()
                .unwrap_or_else(|| tool.clone())
        } else {
            tool.clone()
        };
        if executable_names.insert(name) {
            executable_catalog.push(effective);
        }
    }

    // 2. Wire projection: fresh epoch vs frozen prefix-preserving epoch.
    let mut wire_tools: Vec<Value> = Vec::new();
    let mut wire_names_seen: HashSet<String> = HashSet::new();
    let mut soft_revoked_wire_names: BTreeSet<String> = BTreeSet::new();
    let mut deferred_added_names: BTreeSet<String> = BTreeSet::new();
    let mut keep_gateway_on_wire = false;
    let prefix_preserved: bool;

    if let Some(prev_names) = previous_wire_names {
        prefix_preserved = true;
        if previous_wire_has_gateway && search_gateway_active {
            keep_gateway_on_wire = true;
        }
        // Preserve previously wired non-gateway, non-MCP schemas in their exact
        // original order and bytes (including soft-revoked disabled/plan-mode
        // schemas so the KV cache prefix never shifts).
        for prev_name in &prev_names {
            if is_protected_gateway_tool(prev_name) || is_mcp_tool_name(prev_name) {
                continue;
            }
            let schema = candidate_by_name
                .get(prev_name)
                .or_else(|| authority_by_name.get(prev_name));
            if let Some(s) = schema {
                if wire_names_seen.insert(prev_name.clone()) {
                    wire_tools.push(s.clone());
                    discovery_policy_by_name.insert(prev_name.clone(), "eager".to_owned());
                    if !executable_names.contains(prev_name) {
                        soft_revoked_wire_names.insert(prev_name.clone());
                    }
                }
            }
        }

        // Handle newly appearing candidate wire tools without mutating the
        // frozen prefix whenever the search+execute gateway is already live.
        let can_defer_additions = search_gateway_active && previous_wire_has_gateway;
        for tool in &candidate_wire_tools {
            let name = tool_schema_name(tool);
            if name.is_empty()
                || is_protected_gateway_tool(&name)
                || is_mcp_tool_name(&name)
                || wire_names_seen.contains(&name)
            {
                continue;
            }
            if !executable_names.contains(&name) {
                continue;
            }
            if can_defer_additions && !required_direct.contains(&name) {
                discovery_policy_by_name.insert(name.clone(), "searchable".to_owned());
                deferred_added_names.insert(name);
            } else if wire_names_seen.insert(name.clone()) {
                let effective = if plan_mode {
                    plan_mode_restricted
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| tool.clone())
                } else {
                    tool.clone()
                };
                wire_tools.push(effective);
            }
        }
    } else {
        // Fresh conversation or no valid frozen baseline (Turn 1, or the first
        // turn under a new owner/conversation key): omit disabled and
        // plan-mode-banned tools directly from wire so Turn 1 stays lean.
        // Compaction is NOT a fresh path: it carries the frozen baseline.
        prefix_preserved = false;
        for tool in &candidate_wire_tools {
            let name = tool_schema_name(tool);
            if name.is_empty() || is_mcp_tool_name(&name) {
                continue;
            }
            if !executable_names.contains(&name) {
                continue;
            }
            if wire_names_seen.insert(name.clone()) {
                let effective = if plan_mode {
                    plan_mode_restricted
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| tool.clone())
                } else {
                    tool.clone()
                };
                wire_tools.push(effective);
            }
        }
    }

    let policy_json: Map<String, Value> = discovery_policy_by_name
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let disabled_rules_json: Map<String, Value> = disabled_rule_by_name
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();

    json!({
        "wire_tools": wire_tools,
        "executable_catalog": executable_catalog,
        "discovery_policy_by_name": policy_json,
        "disabled_tools": disabled_tools,
        "disabled_catalog_names": disabled_catalog_names.into_iter().collect::<Vec<_>>(),
        "disabled_rule_by_name": disabled_rules_json,
        "plan_blocked_names": plan_blocked_names.into_iter().collect::<Vec<_>>(),
        "soft_revoked_wire_names": soft_revoked_wire_names.into_iter().collect::<Vec<_>>(),
        "deferred_added_names": deferred_added_names.into_iter().collect::<Vec<_>>(),
        "keep_gateway_on_wire": keep_gateway_on_wire,
        "prefix_preserved": prefix_preserved,
    })
}

fn short_hash(canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest.chars().take(12).collect()
}

fn human_reason(reason: &str) -> &'static str {
    match reason {
        "disabled_by_user" => "disabled by user",
        "plan_mode" => "Plan Mode read-only",
        "re_enabled_by_user" => "re-enabled by user",
        "plan_mode_exit" => "Plan Mode exited",
        "enabled" => "enabled",
        _ => "unavailable",
    }
}

/// Compute an append-only tail `<tool_catalog_delta>` block describing tools
/// added or removed since the conversation's previous turn baseline.
///
/// Strict invariants:
/// - Never emits on Turn 1 (`previous_baseline` absent/null).
/// - Upholds the 2026-11-13 MCP search-only contract: an `mcp__*` tool appears
///   in the delta ONLY if it was already disclosed/called in this conversation
///   OR explicitly disabled/re-enabled via `disabledTools`.
/// - Produces a deterministic 12-hex `instance` key so the context composer
///   appends the note once per real transition and never duplicates it.
pub fn compute_tool_catalog_delta(payload: &Value) -> Value {
    let Some(prev) = payload.get("previous_baseline").and_then(Value::as_object) else {
        return json!({
            "has_delta": false,
            "reason": "initial_turn",
            "instance": "",
            "content": "",
            "provenance": {},
        });
    };

    let prev_exec: BTreeSet<String> =
        value_string_vec(prev.get("executableNames"), MAX_BASELINE_EXECUTABLE_NAMES)
            .into_iter()
            .collect();
    let prev_wire: HashSet<String> =
        value_string_vec(prev.get("wireNames"), MAX_BASELINE_WIRE_NAMES)
            .into_iter()
            .collect();
    let prev_disabled = normalize_disabled_tools(prev.get("disabledTools").unwrap_or(&Value::Null));
    let prev_plan_mode = prev
        .get("planMode")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let curr_exec: BTreeSet<String> = value_string_vec(
        payload.get("current_executable_names"),
        MAX_BASELINE_EXECUTABLE_NAMES,
    )
    .into_iter()
    .collect();
    let curr_wire: HashSet<String> =
        value_string_vec(payload.get("current_wire_names"), MAX_BASELINE_WIRE_NAMES)
            .into_iter()
            .collect();
    let curr_disabled = normalize_disabled_tools(
        payload
            .get("current_disabled_tools")
            .unwrap_or(&Value::Null),
    );
    let curr_plan_mode = payload
        .get("current_plan_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let disabled_catalog: HashSet<String> = value_string_vec(
        payload.get("disabled_catalog_names"),
        MAX_BASELINE_EXECUTABLE_NAMES,
    )
    .into_iter()
    .collect();
    let plan_blocked: HashSet<String> = value_string_vec(
        payload.get("plan_blocked_names"),
        MAX_BASELINE_EXECUTABLE_NAMES,
    )
    .into_iter()
    .collect();
    let disclosed: HashSet<String> = value_string_vec(
        payload.get("disclosed_names"),
        MAX_BASELINE_EXECUTABLE_NAMES,
    )
    .into_iter()
    .collect();
    let soft_revoked_count = payload
        .get("soft_revoked_wire_names")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let prefix_preserved = payload
        .get("prefix_preserved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gateway = payload
        .get("gateway")
        .and_then(Value::as_str)
        .unwrap_or("execute");

    let mut removed: Vec<Value> = Vec::new();
    for name in prev_exec.difference(&curr_exec) {
        if is_protected_gateway_tool(name) {
            continue;
        }
        let explicitly_disabled =
            disabled_catalog.contains(name) || is_tool_disabled(name, "", &curr_disabled);
        let exact_disabled = curr_disabled.iter().any(|r| r == name);
        // 2026-11-13 MCP search-only invariant: never leak undisclosed MCP
        // catalog names (e.g. from a server wildcard `mcp__github__*`) into
        // context when the model never saw or searched them.
        if is_mcp_tool_name(name)
            && !disclosed.contains(name)
            && !prev_wire.contains(name)
            && !exact_disabled
        {
            continue;
        }
        let reason = if explicitly_disabled {
            "disabled_by_user"
        } else if plan_blocked.contains(name) || (curr_plan_mode && !prev_plan_mode) {
            "plan_mode"
        } else {
            "unavailable"
        };
        removed.push(json!({
            "name": name,
            "reason": reason,
            "wasOnWire": prev_wire.contains(name),
        }));
    }

    let mut added: Vec<Value> = Vec::new();
    for name in curr_exec.difference(&prev_exec) {
        if is_protected_gateway_tool(name) {
            continue;
        }
        let was_explicitly_disabled = is_tool_disabled(name, "", &prev_disabled);
        let was_exact_disabled = prev_disabled.iter().any(|r| r == name);
        if is_mcp_tool_name(name)
            && !disclosed.contains(name)
            && !curr_wire.contains(name)
            && !was_exact_disabled
        {
            continue;
        }
        let reason = if was_explicitly_disabled {
            "re_enabled_by_user"
        } else if prev_plan_mode && !curr_plan_mode {
            "plan_mode_exit"
        } else {
            "enabled"
        };
        let via = if curr_wire.contains(name) {
            "direct"
        } else if !gateway.is_empty() {
            gateway
        } else {
            "execute"
        };
        added.push(json!({
            "name": name,
            "reason": reason,
            "via": via,
        }));
    }

    if removed.is_empty() && added.is_empty() {
        return json!({
            "has_delta": false,
            "reason": "no_tool_change",
            "instance": "",
            "content": "",
            "provenance": {},
        });
    }

    let mut lines = vec![
        "<tool_catalog_delta>".to_owned(),
        "Tool availability changed since the previous turn (earlier tool schemas stay frozen for prompt-cache stability):".to_owned(),
    ];

    if !removed.is_empty() {
        lines.push("Removed / disabled (do NOT call even if declared earlier):".to_owned());
        for entry in removed.iter().take(MAX_DELTA_SHOWN_PER_SECTION) {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("- {name} ({})", human_reason(reason)));
        }
        if removed.len() > MAX_DELTA_SHOWN_PER_SECTION {
            lines.push(format!(
                "- …and {} more removed/disabled tool(s).",
                removed.len() - MAX_DELTA_SHOWN_PER_SECTION
            ));
        }
    }

    if !added.is_empty() {
        lines.push("Added / re-enabled:".to_owned());
        for entry in added.iter().take(MAX_DELTA_SHOWN_PER_SECTION) {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
            let via = entry.get("via").and_then(Value::as_str).unwrap_or("direct");
            if via == "direct" {
                lines.push(format!(
                    "- {name} ({}; call directly)",
                    human_reason(reason)
                ));
            } else {
                lines.push(format!(
                    "- {name} ({}; inspect schema via search_tools, run via {via})",
                    human_reason(reason)
                ));
            }
        }
        if added.len() > MAX_DELTA_SHOWN_PER_SECTION {
            lines.push(format!(
                "- …and {} more added/re-enabled tool(s); use search_tools.",
                added.len() - MAX_DELTA_SHOWN_PER_SECTION
            ));
        }
    }

    lines.push("</tool_catalog_delta>".to_owned());

    let canonical_identity = serde_json::to_string(&json!({
        "added": &added,
        "removed": &removed,
        "planMode": curr_plan_mode,
        "disabledTools": &curr_disabled,
    }))
    .unwrap_or_default();
    let instance = short_hash(&canonical_identity);

    let added_names: Vec<&str> = added
        .iter()
        .filter_map(|e| e.get("name").and_then(Value::as_str))
        .take(MAX_DELTA_SHOWN_PER_SECTION)
        .collect();
    let removed_names: Vec<&str> = removed
        .iter()
        .filter_map(|e| e.get("name").and_then(Value::as_str))
        .take(MAX_DELTA_SHOWN_PER_SECTION)
        .collect();

    json!({
        "has_delta": true,
        "reason": "",
        "instance": instance,
        "content": lines.join("\n"),
        "provenance": {
            "added": added_names,
            "removed": removed_names,
            "addedCount": added.len(),
            "removedCount": removed.len(),
            "softRevokedWireCount": soft_revoked_count,
            "prefixPreserved": prefix_preserved,
            "entries": {
                "added": added.into_iter().take(MAX_DELTA_SHOWN_PER_SECTION).collect::<Vec<_>>(),
                "removed": removed.into_iter().take(MAX_DELTA_SHOWN_PER_SECTION).collect::<Vec<_>>(),
            },
        },
    })
}

/// Produce `capability_availability` entries when a `search_tools` query or
/// namespace explicitly targets a tool or MCP server disabled in this
/// conversation, so the model gets a crisp explanation instead of empty misses.
pub fn disabled_tool_search_availability(
    query: &str,
    namespace: &str,
    disabled_tools: &[String],
    disabled_catalog_names: &[String],
    namespace_by_name: &HashMap<String, String>,
) -> Vec<Value> {
    if disabled_tools.is_empty() {
        return Vec::new();
    }
    let clean_query = query.trim().trim_start_matches('+').trim();
    let clean_ns = namespace.trim().to_ascii_lowercase();
    let q_lower = clean_query.to_ascii_lowercase();

    let mut matched: BTreeSet<String> = BTreeSet::new();
    let mut matched_ns: Option<String> = None;

    // 1. Exact disabled tool name match from catalog or explicit rule.
    for name in disabled_catalog_names {
        let name_lower = name.to_ascii_lowercase();
        let tool_ns = namespace_by_name
            .get(name)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !q_lower.is_empty() && name_lower == q_lower {
            matched.insert(name.clone());
            if !tool_ns.is_empty() {
                matched_ns = Some(tool_ns);
            }
        } else if !clean_ns.is_empty() && tool_ns == clean_ns {
            matched.insert(name.clone());
            matched_ns = Some(clean_ns.clone());
        }
    }

    // 2. Direct rule match even if the tool wasn't in authority_catalog (e.g.
    //    exact tool name or `mcp__<server>__*` rule).
    for rule in disabled_tools {
        if !q_lower.is_empty() && rule.eq_ignore_ascii_case(clean_query) {
            matched.insert(rule.clone());
        }
        if let Some(prefix) = rule.strip_suffix("__*") {
            if let Some(server) = prefix.strip_prefix("mcp__") {
                if (!clean_ns.is_empty() && clean_ns == server.to_ascii_lowercase())
                    || (!q_lower.is_empty()
                        && (q_lower == server.to_ascii_lowercase()
                            || q_lower
                                .starts_with(&format!("mcp__{}__", server.to_ascii_lowercase()))))
                {
                    matched_ns = Some(server.to_ascii_lowercase());
                    if matched.is_empty() {
                        matched.insert(rule.clone());
                    }
                }
            }
        }
        if let Some(ns) = rule.strip_prefix("namespace:") {
            if !clean_ns.is_empty() && clean_ns == ns {
                matched_ns = Some(ns.to_owned());
                if matched.is_empty() {
                    matched.insert(rule.clone());
                }
            }
        }
    }

    if matched.is_empty() && matched_ns.is_none() {
        return Vec::new();
    }

    let matched_vec: Vec<String> = matched.into_iter().take(16).collect();
    let ns_label = matched_ns.unwrap_or_else(|| "conversation".to_owned());
    let single_name =
        if matched_vec.len() == 1 && !matched_vec[0].contains('*') && !matched_vec[0].contains(':')
        {
            Some(matched_vec[0].clone())
        } else {
            None
        };

    let mut row = json!({
        "capability": "conversation_tool_policy",
        "namespace": ns_label,
        "available": false,
        "reason_code": "tool_disabled_by_user",
        "matched_tools": matched_vec,
        "message": "One or more requested tools are disabled in this conversation by the user.",
        "recovery_hint": "Do not retry or work around disabled tools unless the user re-enables them in this conversation.",
    });
    if let Some(name) = single_name {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("tool_name".to_owned(), Value::String(name));
        }
    }
    vec![row]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fn_tool(name: &str) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": format!("Tool {name}"),
                "parameters": {"type": "object", "properties": {}}
            }
        })
    }

    #[test]
    fn normalizes_and_matches_exact_server_and_namespace_rules() {
        let rules = normalize_disabled_tools(&json!([
            "  edit_file ",
            "edit_file",
            "search_tools",
            "execute",
            "mcp__github__*",
            "namespace:Browser",
            "bad rule with space",
            "",
            123
        ]));
        assert_eq!(
            rules,
            vec!["edit_file", "mcp__github__*", "namespace:browser"]
        );
        assert_eq!(
            matching_disabled_rule("edit_file", "project", &rules).as_deref(),
            Some("edit_file")
        );
        assert_eq!(
            matching_disabled_rule("mcp__github__create_issue", "github", &rules).as_deref(),
            Some("mcp__github__*")
        );
        assert_eq!(
            matching_disabled_rule("browser_click", "browser", &rules).as_deref(),
            Some("namespace:browser")
        );
        assert!(matching_disabled_rule("read_files", "project", &rules).is_none());
        // Protected gateways are never disabled even by namespace or name.
        assert!(matching_disabled_rule("search_tools", "gateway", &rules).is_none());
        assert!(matching_disabled_rule("execute", "gateway", &rules).is_none());
    }

    #[test]
    fn reconcile_fresh_turn_drops_disabled_and_plan_banned_tools() {
        let authority = vec![
            fn_tool("read_files"),
            fn_tool("edit_file"),
            fn_tool("web_search"),
            fn_tool("mcp__github__list_prs"),
        ];
        let candidates = vec![
            fn_tool("read_files"),
            fn_tool("edit_file"),
            fn_tool("web_search"),
        ];
        let res = reconcile_tool_lifecycle(&json!({
            "authority_catalog": authority,
            "candidate_wire_tools": candidates,
            "namespace_by_name": {
                "read_files": "project",
                "edit_file": "project",
                "web_search": "search",
                "mcp__github__list_prs": "github"
            },
            "discovery_policy_by_name": {
                "read_files": "eager",
                "edit_file": "eager",
                "web_search": "eager",
                "mcp__github__list_prs": "searchable"
            },
            "disabled_tools": ["web_search"],
            "plan_mode": true,
            "plan_mode_banned_names": ["edit_file"],
            "search_gateway_active": true,
        }));
        let wire_names: Vec<&str> = res["wire_tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        let exec_names: Vec<&str> = res["executable_catalog"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(wire_names, vec!["read_files"]);
        assert_eq!(exec_names, vec!["read_files", "mcp__github__list_prs"]);
        assert_eq!(res["prefix_preserved"], false);
    }

    #[test]
    fn reconcile_frozen_turn_preserves_wire_on_deletion_plan_mode_and_addition() {
        let authority = vec![
            fn_tool("read_files"),
            fn_tool("edit_file"),
            fn_tool("web_search"),
            fn_tool("generate_image"),
            fn_tool("mcp__github__list_prs"),
        ];
        // Turn 2: user disabled web_search, entered Plan Mode (banning edit_file),
        // and enabled generate_image (newly exposed candidate).
        let candidates = vec![
            fn_tool("read_files"),
            fn_tool("edit_file"),
            fn_tool("web_search"),
            fn_tool("generate_image"),
        ];
        let res = reconcile_tool_lifecycle(&json!({
            "previous_wire_names": ["read_files", "edit_file", "web_search", "search_tools", "execute"],
            "previous_wire_has_gateway": true,
            "authority_catalog": authority,
            "candidate_wire_tools": candidates,
            "namespace_by_name": {
                "read_files": "project",
                "edit_file": "project",
                "web_search": "search",
                "generate_image": "image",
                "mcp__github__list_prs": "github"
            },
            "discovery_policy_by_name": {
                "read_files": "eager",
                "edit_file": "eager",
                "web_search": "eager",
                "generate_image": "eager",
                "mcp__github__list_prs": "searchable"
            },
            "disabled_tools": ["web_search"],
            "plan_mode": true,
            "plan_mode_banned_names": ["edit_file"],
            "search_gateway_active": true,
        }));
        let wire_names: Vec<&str> = res["wire_tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        let exec_names: Vec<&str> = res["executable_catalog"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        // Top-level wire order is IDENTICAL to Turn 1!
        assert_eq!(wire_names, vec!["read_files", "edit_file", "web_search"]);
        // Executable catalog excludes disabled web_search & plan-banned edit_file,
        // while admitting newly enabled generate_image as deferred/searchable!
        assert_eq!(
            exec_names,
            vec!["read_files", "generate_image", "mcp__github__list_prs"]
        );
        assert_eq!(
            res["soft_revoked_wire_names"],
            json!(["edit_file", "web_search"])
        );
        assert_eq!(res["deferred_added_names"], json!(["generate_image"]));
        assert_eq!(
            res["discovery_policy_by_name"]["generate_image"],
            "searchable"
        );
        assert_eq!(res["keep_gateway_on_wire"], true);
        assert_eq!(res["prefix_preserved"], true);
    }

    #[test]
    fn delta_respects_turn1_silence_and_mcp_search_only_invariant() {
        // Turn 1: no baseline => silent
        let t1 = compute_tool_catalog_delta(&json!({
            "current_executable_names": ["read_files", "mcp__github__list_prs"],
            "current_wire_names": ["read_files"],
        }));
        assert_eq!(t1["has_delta"], false);
        assert_eq!(t1["reason"], "initial_turn");

        // Turn 2: unsearched MCP server connects & disconnects => silent!
        let prev = build_tool_wire_baseline(
            1,
            "conv-1",
            "",
            &[
                "read_files".into(),
                "edit_file".into(),
                "search_tools".into(),
                "execute".into(),
            ],
            &[
                "read_files".into(),
                "edit_file".into(),
                "mcp__slack__post".into(),
            ],
            &[],
            false,
        );
        let t2_mcp_noise = compute_tool_catalog_delta(&json!({
            "previous_baseline": prev,
            "current_executable_names": ["read_files", "edit_file", "mcp__github__list_prs"],
            "current_wire_names": ["read_files", "edit_file", "search_tools", "execute"],
            "disclosed_names": [],
        }));
        assert_eq!(t2_mcp_noise["has_delta"], false);

        // Turn 2: user disables edit_file and a previously-disclosed MCP tool, and enables generate_image
        let t2_real = compute_tool_catalog_delta(&json!({
            "previous_baseline": prev,
            "current_executable_names": ["read_files", "generate_image"],
            "current_wire_names": ["read_files", "edit_file", "search_tools", "execute"],
            "current_disabled_tools": ["edit_file", "mcp__slack__post"],
            "disabled_catalog_names": ["edit_file", "mcp__slack__post"],
            "disclosed_names": ["mcp__slack__post"],
            "soft_revoked_wire_names": ["edit_file"],
            "prefix_preserved": true,
            "gateway": "execute",
        }));
        assert_eq!(t2_real["has_delta"], true);
        let content = t2_real["content"].as_str().unwrap();
        assert!(content.contains("<tool_catalog_delta>"));
        assert!(content.contains("- edit_file (disabled by user)"));
        assert!(content.contains("- mcp__slack__post (disabled by user)"));
        assert!(content.contains(
            "- generate_image (enabled; inspect schema via search_tools, run via execute)"
        ));
        assert_eq!(t2_real["provenance"]["removedCount"], 2);
        assert_eq!(t2_real["provenance"]["addedCount"], 1);
        assert_eq!(t2_real["provenance"]["prefixPreserved"], true);
    }

    #[test]
    fn baseline_validation_enforces_owner_conv_and_carries_across_compaction() {
        let slot = build_tool_wire_baseline(
            7,
            "conv-a",
            "epoch-1",
            &["read_files".into(), "edit_file".into()],
            &["read_files".into(), "edit_file".into()],
            &["web_search".into()],
            false,
        );
        assert!(validate_tool_wire_baseline(&slot, 7, "conv-a", "epoch-1").is_some());
        // Different owner or cloned conversation cannot inherit the wire freeze.
        assert!(validate_tool_wire_baseline(&slot, 8, "conv-a", "epoch-1").is_none());
        assert!(validate_tool_wire_baseline(&slot, 7, "conv-b", "epoch-1").is_none());
        // Compaction advances the boundary => the baseline is carried forward
        // verbatim (re-tagged) so the wire tool prefix stays byte-identical.
        let carried = validate_tool_wire_baseline(&slot, 7, "conv-a", "epoch-2")
            .expect("compaction must carry the frozen wire baseline forward");
        assert_eq!(carried["compactionBoundary"], json!("epoch-2"));
        assert_eq!(carried["wireNames"], slot["wireNames"]);
        assert_eq!(carried["executableNames"], slot["executableNames"]);
        assert_eq!(carried["disabledTools"], slot["disabledTools"]);
        assert_eq!(carried["planMode"], slot["planMode"]);
        assert_eq!(carried["hasGateway"], slot["hasGateway"]);
        // Explicit reset or version mismatch still discards the baseline for GC.
        let mut reset_slot = slot.clone();
        reset_slot["reset"] = json!(true);
        assert!(validate_tool_wire_baseline(&reset_slot, 7, "conv-a", "epoch-2").is_none());
        let mut stale_version = slot.clone();
        stale_version["version"] = json!(TOOL_WIRE_BASELINE_VERSION + 1);
        assert!(validate_tool_wire_baseline(&stale_version, 7, "conv-a", "epoch-2").is_none());
    }
}
