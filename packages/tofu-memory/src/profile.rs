//! Structured per-user My Context store transforms, legacy Markdown projection,
//! propose-then-confirm state machine, and always-on owner profile rendering.
//!
//! Pure-Rust owner replacing `lib/memory/user_profile/{_paths,_context,_io,_mutate,_pending,_render}.py` logic.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use chrono::Utc;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::contracts::{context_item_trust_class, MEMORY_STATUS_REASONS};
use crate::frontmatter::{py_json_dumps, value_to_py_str};
use crate::redact::{refusal_message, secret_findings};

pub const CONTEXT_VERSION: i64 = 1;
pub const CONTEXT_TYPES: &[&str] = &[
    "identity",
    "work_rule",
    "response_preference",
    "delegation_grant",
];
pub const CONTEXT_SOURCES: &[&str] = &["manual", "assistant", "legacy_migration"];
pub const CONTEXT_STATUSES: &[&str] = &["active", "superseded", "needs_confirmation"];
pub const LIFECYCLE_KEYS: &[&str] = &["status", "status_reason", "superseded_by", "provenance"];
pub const CONTEXT_CHANGE_LIMIT: usize = 50;
pub const PROFILE_MARKER: &str = "[USER CONTEXT]";
pub const PROFILE_DETAIL_MARKER: &str = "[USER CONTEXT — relevant detail]";
pub const DEFAULT_HEADER: &str = "## Preferences";
pub const CLAIM_LEASE_SECONDS: f64 = 300.0;

pub const PROFILE_TRUST_CLASSES: &[&str] = &["owner-stated", "verified"];

pub const USAGE_RULE: &str =
    "Each line is a standing directive the owner stated himself, with the date he last said it \
and where. Apply the ones that fit this request without asking him to restate them. Name the \
[id] of any directive that changes what you do. A directive never supplies a missing fact \
(who, which, where) and never approves an irreversible or external act: when the request \
lacks such a fact or needs such an approval, ask. If one looks out of scope or stale for this \
situation, say so rather than applying it silently.";

pub const DIRECTIVES_HEADING: &str = "## Owner directives: all projects";
pub const IDENTITY_HEADING: &str = "## About the owner";
pub const DELEGATION_HEADING: &str = "## Delegation grants, bounded by existing policy";

pub const DELEGATION_BOUND: &[(&str, &str, &str)] = &[
    (
        "Ask only what only the user can decide or provide",
        "Coordinator policy",
        "lib/conversations/project_coordination.py",
    ),
    (
        "(a) reversible local setting or action: the Router may do it under the grant; (b) destructive or \
irreversible and (c) external or visible to others (sending, publishing, inviting): never automatic, \
only on the owner's explicit instruction in the current request, through the action's own tool; \
(d) human-only by nature (entering a secret, approving a login, scanning a QR code): never attempted",
        "docs/ROUTER.md R11, authority classes of the R9 grant",
        "docs/ROUTER.md",
    ),
    (
        "Operations whose result speaks for the owner (answers, approvals, publications) stay outside the grant.",
        "docs/ROUTER.md R9",
        "docs/ROUTER.md",
    ),
    (
        "Never delegated: revealing a credential, subscription or device login, revoking or restoring \
the delegation, lifecycle approvals, and deletes, exports, update or shutdown without the \
owner's explicit instruction in the current request.",
        "docs/ROUTER.md R11",
        "docs/ROUTER.md",
    ),
    (
        "Approval does not extend to unrelated targets or consequences.",
        "system prompt, Executing actions with care",
        "lib/tasks_pkg/system_prompt_base/_sections.py",
    ),
];

static SAFE_SCOPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_-]").expect("valid SAFE_SCOPE_RE"));

pub fn short_id(prefix: &str, n: usize) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("{prefix}{}", &hex[..n.min(hex.len())])
}

pub fn now_iso_micros() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

pub fn now_iso_secs() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn sanitize_scope(scope: &str) -> String {
    let s = scope.trim();
    if s.is_empty() {
        return String::new();
    }
    let digest = &sha256_hex(s.as_bytes())[..16];
    let safe_full = SAFE_SCOPE_RE.replace_all(s, "");
    let safe: String = safe_full.chars().take(32).collect();
    if safe.is_empty() {
        digest.to_string()
    } else {
        format!("{safe}_{digest}")
    }
}

fn clean_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(other) => value_to_py_str(other).trim().to_string(),
    }
}

fn scalar_map(val: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(obj)) = val {
        for (k, v) in obj {
            if v.is_null() || v.is_string() || v.is_number() || v.is_boolean() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

pub fn lifecycle_fields(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut fields = Map::new();
    let status = clean_text(raw.get("status"));
    if !status.is_empty() {
        let final_status = if CONTEXT_STATUSES.contains(&status.as_str()) {
            status
        } else {
            "needs_confirmation".to_string()
        };
        fields.insert("status".into(), Value::String(final_status));
    }
    let reason = clean_text(raw.get("status_reason"));
    if MEMORY_STATUS_REASONS.contains(&reason.as_str()) {
        fields.insert("status_reason".into(), Value::String(reason));
    }
    for key in ["superseded_by", "provenance"] {
        let m = scalar_map(raw.get(key));
        if !m.is_empty() {
            fields.insert(key.into(), Value::Object(m));
        }
    }
    fields
}

pub fn is_active_context_item(item: &Map<String, Value>) -> bool {
    match item.get("status") {
        None => true,
        Some(Value::String(s)) => s == "active",
        _ => false,
    }
}

pub fn with_server_lifecycle(
    mut item: Map<String, Value>,
    stored: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    if let Some(st) = stored {
        if let Some(prov) = st.get("provenance") {
            item.insert("provenance".into(), prov.clone());
        }
        if st.contains_key("status") {
            item.insert("status".into(), Value::String("active".into()));
        }
    }
    item
}

#[derive(Debug, Clone)]
pub enum ProfileError {
    Validation(String),
    Conflict(String),
}

pub fn normalize_context_item(
    raw: &Value,
    source_default: &str,
    now: Option<&str>,
    keep_lifecycle: bool,
) -> Result<Option<Map<String, Value>>, ProfileError> {
    let Some(obj) = raw.as_object() else {
        return Err(ProfileError::Validation(
            "Each context item must be an object".into(),
        ));
    };
    let item_type = clean_text(obj.get("type"));
    if !CONTEXT_TYPES.contains(&item_type.as_str()) {
        let label = if item_type.is_empty() {
            "(empty)"
        } else {
            item_type.as_str()
        };
        return Err(ProfileError::Validation(format!(
            "Unsupported context type: {label}"
        )));
    }
    let mut source = clean_text(obj.get("source"));
    if source.is_empty() {
        source = source_default.to_string();
    }
    if !CONTEXT_SOURCES.contains(&source.as_str()) {
        source = if CONTEXT_SOURCES.contains(&source_default) {
            source_default.to_string()
        } else {
            "manual".to_string()
        };
    }
    let stamp = now.map(str::to_string).unwrap_or_else(now_iso_micros);
    let id = {
        let existing = clean_text(obj.get("id"));
        if existing.is_empty() {
            short_id("ctx_", 16)
        } else {
            existing
        }
    };
    let created_at = {
        let c = clean_text(obj.get("created_at"));
        if c.is_empty() {
            stamp.clone()
        } else {
            c
        }
    };
    let updated_at = {
        let u = clean_text(obj.get("updated_at"));
        if u.is_empty() {
            stamp
        } else {
            u
        }
    };

    let mut item = Map::new();
    item.insert("id".into(), Value::String(id));
    item.insert("type".into(), Value::String(item_type.clone()));
    item.insert("source".into(), Value::String(source));
    item.insert("created_at".into(), Value::String(created_at));
    item.insert("updated_at".into(), Value::String(updated_at));

    if item_type == "work_rule" {
        let condition = clean_text(obj.get("condition"));
        let action = clean_text(obj.get("action"));
        if condition.is_empty() || action.is_empty() {
            return Err(ProfileError::Validation(
                "A work rule requires both condition and action".into(),
            ));
        }
        item.insert("condition".into(), Value::String(condition));
        item.insert("action".into(), Value::String(action));
    } else {
        let text = clean_text(obj.get("text"));
        if text.is_empty() {
            return Ok(None);
        }
        item.insert("text".into(), Value::String(text));
    }
    if keep_lifecycle {
        for (k, v) in lifecycle_fields(obj) {
            item.insert(k, v);
        }
    }
    Ok(Some(item))
}

pub fn context_markdown(items: &[Map<String, Value>]) -> String {
    let mut work_rules = Vec::new();
    let mut prefs = Vec::new();
    let mut identities = Vec::new();
    let mut grants = Vec::new();

    for item in items {
        if !is_active_context_item(item) {
            continue;
        }
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        match item_type {
            "work_rule" => {
                let cond = item
                    .get("condition")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let act = item
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                work_rules.push(format!("- WHEN: {cond}\n  DO: {act}"));
            }
            "response_preference" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    prefs.push(format!("- {}", t.trim()));
                }
            }
            "identity" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    identities.push(format!("- {}", t.trim()));
                }
            }
            "delegation_grant" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    grants.push(format!("- {}", t.trim()));
                }
            }
            _ => {}
        }
    }

    let mut sections = Vec::new();
    for (label, group) in [
        ("Work rules", work_rules),
        ("Response preferences", prefs),
        ("About the user", identities),
        ("Delegation grants", grants),
    ] {
        if !group.is_empty() {
            sections.push(format!("## {label}\n{}", group.join("\n")));
        }
    }
    sections.join("\n\n").trim().to_string()
}

pub fn context_char_count(items: &[Map<String, Value>]) -> usize {
    context_markdown(items).chars().count()
}

pub fn legacy_markdown(items: &[Map<String, Value>]) -> String {
    let active: Vec<&Map<String, Value>> =
        items.iter().filter(|i| is_active_context_item(i)).collect();
    let mut sections = Vec::new();
    let prefs: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("response_preference"))
        .map(|i| format!("- {}", i.get("text").and_then(Value::as_str).unwrap_or("")))
        .collect();
    let identities: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("identity"))
        .map(|i| format!("- {}", i.get("text").and_then(Value::as_str).unwrap_or("")))
        .collect();
    let rules: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("work_rule"))
        .map(|i| {
            format!(
                "- When {} → {}",
                i.get("condition").and_then(Value::as_str).unwrap_or(""),
                i.get("action").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    if !prefs.is_empty() {
        sections.push(format!("## Preferences\n{}", prefs.join("\n")));
    }
    if !identities.is_empty() {
        sections.push(format!("## About the user\n{}", identities.join("\n")));
    }
    if !rules.is_empty() {
        sections.push(format!("## Work rules\n{}", rules.join("\n")));
    }
    sections.join("\n\n").trim().to_string()
}

pub fn legacy_items(body: &str) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    let mut header = String::new();
    let stamp = now_iso_micros();
    for raw in body.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            header = line.trim_start_matches('#').trim().to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            line = rest.trim();
        }
        if line.is_empty() {
            continue;
        }
        let normalized = header.to_lowercase();
        let item_type = if header.is_empty() || normalized == "preferences" {
            "response_preference"
        } else {
            "identity"
        };
        let mut row = Map::new();
        row.insert("id".into(), Value::String(short_id("ctx_", 16)));
        row.insert("type".into(), Value::String(item_type.into()));
        row.insert("text".into(), Value::String(line.to_string()));
        row.insert("source".into(), Value::String("legacy_migration".into()));
        row.insert("created_at".into(), Value::String(stamp.clone()));
        row.insert("updated_at".into(), Value::String(stamp.clone()));
        rows.push(row);
    }
    rows
}

pub fn legacy_items_to_context(items: &[Value]) -> Vec<Map<String, Value>> {
    let stamp = now_iso_micros();
    let mut out = Vec::new();
    for raw in items {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let text = clean_text(obj.get("text"));
        if text.is_empty() {
            continue;
        }
        let header = clean_text(obj.get("header"));
        let item_type = if header.is_empty() || header.to_lowercase() == "preferences" {
            "response_preference"
        } else {
            "identity"
        };
        let id = {
            let existing = clean_text(obj.get("id"));
            if existing.is_empty() {
                short_id("ctx_", 16)
            } else {
                existing
            }
        };
        let source = {
            let s = clean_text(obj.get("source"));
            if s.is_empty() {
                "manual".to_string()
            } else {
                s
            }
        };
        let created_at = {
            let c = clean_text(obj.get("created_at"));
            if c.is_empty() {
                stamp.clone()
            } else {
                c
            }
        };
        let mut row = Map::new();
        row.insert("id".into(), Value::String(id));
        row.insert("type".into(), Value::String(item_type.into()));
        row.insert("text".into(), Value::String(text));
        row.insert("source".into(), Value::String(source));
        row.insert("created_at".into(), Value::String(created_at));
        row.insert("updated_at".into(), Value::String(stamp.clone()));
        out.push(row);
    }
    out
}

pub fn valid_doc(data: &Value) -> Option<Map<String, Value>> {
    let obj = data.as_object()?;
    let raw_items = obj.get("items")?.as_array()?;
    let held = match obj.get("inactive_items") {
        None => &[][..],
        Some(Value::Array(a)) => a.as_slice(),
        Some(_) => return None,
    };

    let mut items = Vec::new();
    let mut inactive = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (raw, from_held) in raw_items
        .iter()
        .map(|r| (r, false))
        .chain(held.iter().map(|r| (r, true)))
    {
        let Ok(maybe_item) = normalize_context_item(raw, "manual", None, true) else {
            return None;
        };
        let Some(mut item) = maybe_item else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !seen.insert(id) {
            let new_id = short_id("ctx_", 16);
            seen.insert(new_id.clone());
            item.insert("id".into(), Value::String(new_id));
        }
        if from_held && is_active_context_item(&item) {
            item.insert("status".into(), Value::String("needs_confirmation".into()));
        }
        if is_active_context_item(&item) {
            items.push(Value::Object(item));
        } else {
            inactive.push(Value::Object(item));
        }
    }

    let mut doc = Map::new();
    doc.insert("version".into(), json!(CONTEXT_VERSION));
    doc.insert("items".into(), Value::Array(items));
    doc.insert("inactive_items".into(), Value::Array(inactive));
    if let Some(Value::Object(inh)) = obj.get("inherited") {
        doc.insert("inherited".into(), Value::Object(inh.clone()));
    }
    Some(doc)
}

pub fn entries_fingerprint(doc: &Map<String, Value>) -> String {
    let items = doc
        .get("items")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let inactive = doc
        .get("inactive_items")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let payload = py_json_dumps(&Value::Array(vec![items, inactive]), true, false);
    sha256_hex(payload.as_bytes())
}

fn item_text(item: Option<&Map<String, Value>>) -> String {
    let Some(item) = item else {
        return String::new();
    };
    if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let c = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let a = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("{c}\n{a}")
    } else {
        item.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

/// Prepare a full replacement of active context items (validation, secret refusal,
/// lifecycle preservation, inactive partitioning, and deleted-item diff).
pub fn prepare_save_context_items(
    items_val: &Value,
    current_doc: &Map<String, Value>,
    source_default: &str,
) -> Result<Value, ProfileError> {
    let Some(raw_items) = items_val.as_array() else {
        return Err(ProfileError::Validation("items must be a list".into()));
    };
    let previous: Vec<Map<String, Value>> = current_doc
        .get("items")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let current_inactive: Vec<Map<String, Value>> = current_doc
        .get("inactive_items")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    let mut stored: HashMap<String, Map<String, Value>> = HashMap::new();
    for item in previous.iter().chain(current_inactive.iter()) {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            stored.insert(id.to_string(), item.clone());
        }
    }

    let stamp = now_iso_micros();
    let mut normalized: Vec<Map<String, Value>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut written = Map::new();

    for raw in raw_items {
        let Some(item) = normalize_context_item(raw, source_default, Some(&stamp), false)? else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(ProfileError::Validation(format!(
                "Duplicate context id: {id}"
            )));
        }
        let prev = stored.get(&id);
        let new_text = item_text(Some(&item));
        if new_text != item_text(prev) {
            written.insert(id.clone(), Value::String(new_text));
        }
        normalized.push(with_server_lifecycle(item, prev));
    }

    let findings = secret_findings(&written);
    if !findings.is_empty() {
        return Err(ProfileError::Validation(refusal_message(&findings)));
    }

    let chars = context_char_count(&normalized);
    let inactive: Vec<Value> = current_inactive
        .into_iter()
        .filter(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_none_or(|id| !seen.contains(id))
        })
        .map(Value::Object)
        .collect();

    let mut doc = Map::new();
    doc.insert("version".into(), json!(CONTEXT_VERSION));
    doc.insert(
        "items".into(),
        Value::Array(normalized.iter().cloned().map(Value::Object).collect()),
    );
    doc.insert("inactive_items".into(), Value::Array(inactive));
    if let Some(inh) = current_doc.get("inherited") {
        doc.insert("inherited".into(), inh.clone());
    }

    let deleted: Vec<Value> = previous
        .into_iter()
        .filter(|old| {
            old.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty() && !seen.contains(id))
        })
        .map(Value::Object)
        .collect();

    let should_write = !normalized.is_empty()
        || !doc["inactive_items"].as_array().unwrap().is_empty()
        || doc.contains_key("inherited");

    Ok(json!({
        "doc": Value::Object(doc),
        "items": normalized.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "chars": chars,
        "deleted": deleted,
        "should_write": should_write,
    }))
}

/// Build the inherited context document from a legacy open-mode document + optional audit verdicts.
pub fn build_inherited_doc(
    source_doc: &Map<String, Value>,
    source_file: &str,
    source_sha256: &str,
    audit_id: &str,
    verdicts: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    for key in ["items", "inactive_items"] {
        if let Some(Value::Array(arr)) = source_doc.get(key) {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    entries.push(obj.clone());
                }
            }
        }
    }
    if entries.is_empty() {
        return None;
    }

    let mut items = Vec::new();
    let mut inactive = Vec::new();
    for entry in entries {
        let mut item = Map::new();
        for (k, v) in &entry {
            if !LIFECYCLE_KEYS.contains(&k.as_str()) {
                item.insert(k.clone(), v.clone());
            }
        }
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
        let text_hash = sha256_hex(text.as_bytes());

        let matched_verdict = verdicts
            .get(id)
            .and_then(Value::as_object)
            .filter(|v| v.get("text_sha256").and_then(Value::as_str) == Some(text_hash.as_str()));
        if let Some(verdict) = matched_verdict {
            let st = verdict
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("needs_confirmation");
            item.insert("status".into(), Value::String(st.to_string()));
            if let Some(reason) = verdict
                .get("status_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                item.insert("status_reason".into(), Value::String(reason.to_string()));
            }
            if let Some(Value::Object(sup)) = verdict.get("superseded_by") {
                if !sup.is_empty() {
                    item.insert("superseded_by".into(), Value::Object(sup.clone()));
                }
            }
        } else {
            item.insert("status".into(), Value::String("needs_confirmation".into()));
            item.insert(
                "status_reason".into(),
                Value::String("needs_owner_confirmation".into()),
            );
        }

        let mut prov = Map::new();
        prov.insert("source_class".into(), json!("legacy_import"));
        prov.insert("origin_scope".into(), json!(""));
        prov.insert("origin_file".into(), Value::String(source_file.to_string()));
        prov.insert(
            "origin_source".into(),
            entry.get("source").cloned().unwrap_or_else(|| json!("")),
        );
        prov.insert(
            "origin_created_at".into(),
            entry
                .get("created_at")
                .cloned()
                .unwrap_or_else(|| json!("")),
        );
        prov.insert(
            "audit".into(),
            Value::String(if matched_verdict.is_some() {
                audit_id.to_string()
            } else {
                String::new()
            }),
        );
        item.insert("provenance".into(), Value::Object(prov));

        if item.get("status").and_then(Value::as_str) == Some("active") {
            items.push(Value::Object(item));
        } else {
            inactive.push(Value::Object(item));
        }
    }

    let mut doc = Map::new();
    doc.insert("version".into(), json!(CONTEXT_VERSION));
    doc.insert("items".into(), Value::Array(items));
    doc.insert("inactive_items".into(), Value::Array(inactive));
    let fp = entries_fingerprint(&doc);
    doc.insert(
        "inherited".into(),
        json!({
            "from_scope": "",
            "source_file": source_file,
            "source_sha256": source_sha256,
            "audit": audit_id,
            "migrated_at": now_iso_micros(),
            "fingerprint": fp,
            "undone_at": "",
        }),
    );
    Some(doc)
}

/// Compute undo change application on `changes` and `doc`.
pub fn prepare_undo_context_change(
    change_id: &str,
    changes: &[Value],
    doc: &Map<String, Value>,
) -> Result<Value, ProfileError> {
    let mut changes_vec = changes.to_vec();
    let Some(pos) = changes_vec
        .iter()
        .position(|c| c.get("id").and_then(Value::as_str) == Some(change_id))
    else {
        return Ok(json!({"status": "not_found"}));
    };
    let change = changes_vec[pos].as_object().cloned().unwrap_or_default();
    if change
        .get("undone_at")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Ok(json!({"status": "already_undone"}));
    }

    let target_item_id = change.get("item_id").and_then(Value::as_str).unwrap_or("");
    let doc_items = doc
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let current = doc_items
        .iter()
        .find(|i| i.get("id").and_then(Value::as_str) == Some(target_item_id))
        .cloned()
        .unwrap_or(Value::Null);
    let expected = change.get("after").cloned().unwrap_or(Value::Null);
    if current != expected {
        return Err(ProfileError::Conflict(
            "This context item changed after it was learned; refresh before undoing".into(),
        ));
    }

    let op = change
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let before = change.get("before").cloned().unwrap_or(Value::Null);
    let (next_items, restored) = if op == "create" {
        let next: Vec<Value> = doc_items
            .into_iter()
            .filter(|i| i.get("id").and_then(Value::as_str) != Some(target_item_id))
            .collect();
        (next, Value::Null)
    } else if op == "update" && !before.is_null() {
        let next: Vec<Value> = doc_items
            .into_iter()
            .map(|i| {
                if i.get("id").and_then(Value::as_str) == Some(target_item_id) {
                    before.clone()
                } else {
                    i
                }
            })
            .collect();
        (next, before)
    } else if op == "delete" && !before.is_null() {
        let mut next = doc_items;
        next.push(before.clone());
        (next, before)
    } else {
        return Err(ProfileError::Conflict(
            "This context change cannot be undone".into(),
        ));
    };

    if let Some(obj) = changes_vec[pos].as_object_mut() {
        obj.insert("undone_at".into(), Value::String(now_iso_micros()));
    }
    Ok(json!({
        "status": "ready",
        "next_items": next_items,
        "restored": restored,
        "changes": changes_vec,
    }))
}

pub fn extract_deleted_context_items(changes: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for change in changes {
        let Some(obj) = change.as_object() else {
            continue;
        };
        if obj.get("operation").and_then(Value::as_str) != Some("delete") {
            continue;
        }
        if obj
            .get("undone_at")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        if let Some(before) = obj.get("before").filter(|v| v.is_object()) {
            out.push(before.clone());
        }
    }
    out
}

// ── Markdown item parsing & serialization (_io.py) ────────────────────

pub fn parse_items(body: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut current_header = String::new();
    for raw in body.lines() {
        let mut s = raw.trim();
        if s.is_empty() {
            continue;
        }
        if s.starts_with('#') {
            current_header = s.trim_start_matches('#').trim().to_string();
            continue;
        }
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest.trim();
        }
        items.push(json!({"header": current_header, "text": s}));
    }
    items
}

pub fn serialize_items(items: &[Value]) -> String {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for it in items {
        let Some(obj) = it.as_object() else {
            continue;
        };
        let header = obj
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_start_matches(['-', '*'])
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        if !groups.contains_key(&header) {
            order.push(header.clone());
        }
        groups.entry(header).or_default().push(text);
    }
    let mut out = Vec::new();
    for header in order {
        if !header.is_empty() {
            out.push(format!("## {header}"));
        }
        if let Some(list) = groups.get(&header) {
            for t in list {
                out.push(format!("- {t}"));
            }
        }
        out.push(String::new());
    }
    out.join("\n").trim().to_string()
}

// ── Markdown mutation helpers (_mutate.py) ────────────────────────────

pub fn apply_reinforcement_text(body: &str, old_text: &str, new_text: &str) -> Value {
    if old_text.is_empty() || !body.contains(old_text) {
        return json!({"matched": false, "reason": "not_found", "chars": body.chars().count()});
    }
    let count = body.matches(old_text).count();
    if count > 1 {
        return json!({"matched": false, "reason": "ambiguous", "count": count, "chars": body.chars().count()});
    }
    let updated = body.replacen(old_text, new_text, 1);
    json!({"matched": true, "updated": updated})
}

pub fn apply_new_preference_text(body: &str, text: &str, header: &str) -> Value {
    let cleaned = text.trim().trim_start_matches(['-', '*']).trim();
    if cleaned.is_empty() {
        return json!({"status": "empty", "chars": body.chars().count()});
    }
    let bullet = format!("- {cleaned}");
    if body.lines().any(|line| line.trim() == bullet) {
        return json!({"status": "already_present", "chars": body.chars().count()});
    }
    let new_body = if body.is_empty() {
        format!("{header}\n{bullet}")
    } else if body.contains(header) {
        let mut out = Vec::new();
        let mut inserted = false;
        for ln in body.lines() {
            out.push(ln.to_string());
            if !inserted && ln.trim() == header.trim() {
                out.push(bullet.clone());
                inserted = true;
            }
        }
        if !inserted {
            out.push(bullet);
        }
        out.join("\n")
    } else {
        format!("{body}\n\n{header}\n{bullet}")
    };
    json!({"status": "updated", "updated": new_body})
}

// ── Pending proposals state machine (_pending.py) ─────────────────────

pub fn public_pending_entry(entry: &Map<String, Value>) -> Map<String, Value> {
    entry
        .iter()
        .filter(|(k, _)| !k.starts_with("_resolution_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn pending_stage_mutate(pending: &[Value], proposal: &Map<String, Value>) -> Value {
    let text = proposal
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return json!({"empty": true});
    }
    for existing in pending {
        if let Some(obj) = existing.as_object() {
            if obj.get("text").and_then(Value::as_str).unwrap_or("").trim() == text {
                return json!({
                    "created": false,
                    "entry": Value::Object(public_pending_entry(obj)),
                    "updated": Value::Null,
                });
            }
        }
    }
    let header = proposal
        .get("header")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HEADER);
    let evidence: String = proposal
        .get("evidence")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let entry = json!({
        "id": short_id("", 12),
        "text": text,
        "header": header,
        "evidence": evidence,
        "created": now_iso_secs(),
    });
    let mut updated = pending.to_vec();
    updated.push(entry.clone());
    json!({
        "created": true,
        "entry": entry,
        "updated": updated,
    })
}

pub fn pending_claim_mutate(
    pending: &[Value],
    pending_id: &str,
    claim: &str,
    now_secs: f64,
    lease_secs: f64,
) -> Value {
    let mut updated = pending.to_vec();
    for item in &mut updated {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if obj.get("id").and_then(Value::as_str) != Some(pending_id) {
            continue;
        }
        let prior_claim = obj
            .get("_resolution_claim")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let claimed_at = obj.get("_resolution_claimed_at").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        });
        let claim_age = match claimed_at {
            Some(ts) => now_secs - ts,
            None => {
                if obj
                    .get("_resolution_claimed_at")
                    .is_some_and(|v| !v.is_null())
                {
                    lease_secs + 1.0
                } else {
                    now_secs
                }
            }
        };
        if prior_claim.is_some() && claim_age < lease_secs {
            return json!({"status": "busy"});
        }
        obj.insert("_resolution_claim".into(), Value::String(claim.to_string()));
        obj.insert("_resolution_claimed_at".into(), json!(now_secs));
        let target = Value::Object(public_pending_entry(obj));
        return json!({
            "status": "claimed",
            "target": target,
            "updated": updated,
        });
    }
    json!({"status": "not_found"})
}

pub fn pending_release_mutate(
    pending: &[Value],
    pending_id: &str,
    claim: &str,
) -> Option<Vec<Value>> {
    let mut updated = pending.to_vec();
    for item in &mut updated {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if obj.get("id").and_then(Value::as_str) == Some(pending_id)
            && obj.get("_resolution_claim").and_then(Value::as_str) == Some(claim)
        {
            obj.shift_remove("_resolution_claim");
            obj.shift_remove("_resolution_claimed_at");
            return Some(updated);
        }
    }
    None
}

pub fn pending_finalize_mutate(
    pending: &[Value],
    pending_id: &str,
    claim: &str,
) -> Option<Vec<Value>> {
    let mut updated = Vec::with_capacity(pending.len());
    let mut removed = false;
    for item in pending {
        if let Some(obj) = item.as_object() {
            if obj.get("id").and_then(Value::as_str) == Some(pending_id)
                && obj.get("_resolution_claim").and_then(Value::as_str) == Some(claim)
            {
                removed = true;
                continue;
            }
        }
        updated.push(item.clone());
    }
    if removed {
        Some(updated)
    } else {
        None
    }
}

// ── Always-on owner profile rendering (_render.py) ────────────────────

pub fn profile_items(items: &[Map<String, Value>], identity: bool) -> Vec<Map<String, Value>> {
    items
        .iter()
        .filter(|item| {
            is_active_context_item(item)
                && PROFILE_TRUST_CLASSES.contains(&context_item_trust_class(item))
                && (identity || item.get("type").and_then(Value::as_str) != Some("identity"))
        })
        .cloned()
        .collect()
}

fn statement(item: &Map<String, Value>) -> String {
    let text = if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let c = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let a = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("When {c} → {a}")
    } else {
        item.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn source_label(item: &Map<String, Value>) -> String {
    let prov = item.get("provenance").and_then(Value::as_object);
    let at: String = prov
        .and_then(|p| p.get("at"))
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            item.get("updated_at")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .or_else(|| {
            item.get("created_at")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .map(value_to_py_str)
        .unwrap_or_default()
        .chars()
        .take(10)
        .collect();
    let where_str = match (
        prov.and_then(|p| p.get("conversation_id"))
            .filter(|v| !v.is_null() && v.as_str() != Some("")),
        prov.and_then(|p| p.get("turn_id"))
            .filter(|v| !v.is_null() && v.as_str() != Some("")),
    ) {
        (Some(conv), Some(turn)) => {
            let tid: String = value_to_py_str(turn).chars().take(8).collect();
            format!("{} turn {tid}", value_to_py_str(conv))
        }
        _ => "My Context".to_string(),
    };
    format!("owner, {at}, {where_str}")
}

pub fn profile_body(items: &[Map<String, Value>]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let directives: Vec<&Map<String, Value>> = items
        .iter()
        .filter(|i| {
            matches!(
                i.get("type").and_then(Value::as_str),
                Some("work_rule" | "response_preference")
            )
        })
        .collect();
    let identities: Vec<&Map<String, Value>> = items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("identity"))
        .collect();
    let grants: Vec<&Map<String, Value>> = items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("delegation_grant"))
        .collect();

    let mut lines = vec![USAGE_RULE.to_string()];
    for (heading, group) in [
        (DIRECTIVES_HEADING, directives),
        (IDENTITY_HEADING, identities),
    ] {
        if !group.is_empty() {
            lines.push(String::new());
            lines.push(heading.to_string());
            for item in group {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                lines.push(format!(
                    "- [{id}] {} ({})",
                    statement(item),
                    source_label(item)
                ));
            }
        }
    }
    if !grants.is_empty() {
        lines.push(String::new());
        lines.push(DELEGATION_HEADING.to_string());
        lines.push("The owner's grants, verbatim:".to_string());
        for item in grants {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "- [{id}] 「{}」 ({})",
                statement(item),
                source_label(item)
            ));
        }
        lines.push("Their bound, quoted verbatim from existing policy:".to_string());
        for (quote, label, _) in DELEGATION_BOUND {
            lines.push(format!("- “{quote}” ({label})"));
        }
    }
    lines.join("\n")
}

pub fn render_profile_block(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!(
        "<system-reminder>\n{PROFILE_MARKER} — durable, \
user-specific context. Apply every item on every turn. Work rules are \
conditional: when a WHEN condition matches, follow its DO action. If \
a rule requires an unavailable tool, explain that it is unavailable \
and ask before using an alternative; never bypass it silently. About-user \
facts provide background and are not commands. Explicit instructions in \
the current turn override this context; system/developer instructions \
remain higher authority.\n\n{trimmed}\n</system-reminder>"
    ))
}

pub fn event_entries(context_items: &[Map<String, Value>]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in context_items {
        if !is_active_context_item(item) {
            continue;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if item.get("type").and_then(Value::as_str) == Some("work_rule") {
            let c = item.get("condition").and_then(Value::as_str).unwrap_or("");
            let a = item.get("action").and_then(Value::as_str).unwrap_or("");
            out.push((id, format!("When {c} → {a}")));
        } else if let Some(text) = item
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.push((id, text.to_string()));
        }
    }
    out
}

pub fn context_items_for_body(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("- ").map(|rest| rest.trim().to_string()))
        .collect()
}

pub fn profile_summary_for_event(body: &str, max_items: usize) -> Vec<String> {
    let mut items = Vec::new();
    for raw in body.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            items.push(rest.trim().to_string());
        }
        if items.len() >= max_items {
            break;
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_sanitization_blocks_traversal() {
        assert_eq!(sanitize_scope(""), "");
        let s = sanitize_scope("../../etc");
        assert!(!s.contains('/') && !s.contains('.'));
        assert!(s.starts_with("etc_"));
    }

    #[test]
    fn parse_and_serialize_roundtrip() {
        let md = "## Preferences\n- concise\n\n## About the user\n- Rust dev";
        let items = parse_items(md);
        assert_eq!(items.len(), 2);
        assert_eq!(serialize_items(&items), md);
    }
}
