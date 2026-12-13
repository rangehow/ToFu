//! Bounded contracts shared by memory tools, APIs, storage, and search.
//!
//! Pure-Rust authority replacing `packages/tofu-memory/src` logic.

use std::collections::HashSet;
use std::fmt;

use serde_json::{Map, Value};

pub const MEMORY_NAME_MAX_CHARS: usize = 160;
pub const MEMORY_DESCRIPTION_MAX_CHARS: usize = 512;
pub const MEMORY_TRIGGER_MAX_CHARS: usize = MEMORY_DESCRIPTION_MAX_CHARS;
pub const MEMORY_BODY_MAX_CHARS: usize = 32_768;
pub const MEMORY_FRONTMATTER_READ_MAX_CHARS: usize = 65_536;
pub const MEMORY_TAG_MAX_ITEMS: usize = 32;
pub const MEMORY_TAG_MAX_CHARS: usize = 64;
pub const MEMORY_ID_MAX_CHARS: usize = 255;
pub const MEMORY_ID_MAX_BYTES: usize = 255;
pub const MEMORY_GENERATED_ID_MAX_BYTES: usize = 192;
pub const MEMORY_MERGE_MAX_ITEMS: usize = 32;
pub const MEMORY_SEARCH_QUERY_MAX_CHARS: usize = 2_048;
pub const MEMORY_SEARCH_BODY_MAX_CHARS: usize = 2_000;
pub const MEMORY_SEARCH_TOP_K_MIN: i64 = 1;
pub const MEMORY_SEARCH_TOP_K_MAX: i64 = 50;
pub const MEMORY_SEARCH_TOP_K_DEFAULT: i64 = 30;
pub const MEMORY_SEARCH_MODES: &[&str] = &["lessons", "owner"];

pub const MEMORY_STATUSES: &[&str] = &["active", "disproved", "superseded"];
pub const MEMORY_STATUS_REASONS: &[&str] = &[
    "stale",
    "disproved",
    "duplicate",
    "conflicts_with_owner_decision",
    "owner_revoked",
    "needs_owner_confirmation",
];
pub const MEMORY_SOURCE_CLASSES: &[&str] = &["owner_stated", "agent_report"];
pub const MEMORY_POINTER_MAX_CHARS: usize = 512;
pub const MEMORY_TRUST_CLASSES: &[&str] = &["owner-stated", "verified", "inferred", "disproved"];
pub const MEMORY_VERIFIED_BY_ACCEPTED_RESULT: &str = "accepted_result";
pub const MEMORY_VERDICTS: &[&str] = &["confirmed", "contradicted"];
pub const MEMORY_RECORD_AS_NEW: &str = "new";

/// Structured validation error corresponding to `lib.error_envelope.BadRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractError {
    pub message: String,
    pub field: Option<String>,
}

impl ContractError {
    pub fn bad_request(message: impl Into<String>, field: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            field: Some(field.into()),
        }
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ContractError {}

pub fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        let remaining = s.len() - idx;
        if idx > 0 && remaining % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn py_repr_str(value: &str) -> String {
    let use_double = value.contains('\'') && !value.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn memory_trust_class(
    status: Option<&str>,
    source_class: Option<&str>,
    edited_source_class: Option<&str>,
    verified_by: Option<&str>,
) -> &'static str {
    let status = match status {
        Some(s) if !s.is_empty() => s,
        _ => "active",
    };
    if status == "disproved" || status == "superseded" {
        return "disproved";
    }
    if status != "active" {
        return "inferred";
    }
    if source_class == Some("owner_stated") {
        return "owner-stated";
    }
    if matches!(
        source_class,
        Some("owner_confirmed") | Some("legacy_import")
    ) || edited_source_class == Some("owner_stated")
        || verified_by == Some(MEMORY_VERIFIED_BY_ACCEPTED_RESULT)
    {
        return "verified";
    }
    "inferred"
}

pub fn context_source_class_for_write_path(source: &str) -> &'static str {
    match source {
        "manual" => "owner_stated",
        "assistant" => "agent_report",
        "legacy_migration" => "legacy_import",
        _ => "unrecorded",
    }
}

pub fn value_truthy_string(val: Option<&Value>) -> Option<String> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Bool(false)) => None,
        Some(Value::Bool(true)) => Some("True".to_string()),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                None
            } else {
                Some(n.to_string())
            }
        }
        Some(other) => {
            let s = other.to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    }
}

pub fn context_item_source_class(item: &Map<String, Value>) -> String {
    if let Some(Value::Object(prov)) = item.get("provenance") {
        if let Some(sc) = value_truthy_string(prov.get("source_class")) {
            return sc;
        }
    }
    let source = item.get("source").and_then(Value::as_str).unwrap_or("");
    context_source_class_for_write_path(source).to_string()
}

pub fn context_item_trust_class(item: &Map<String, Value>) -> &'static str {
    let prov = item.get("provenance").and_then(Value::as_object);
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("active");
    let source_class = context_item_source_class(item);
    let edited = prov
        .and_then(|p| p.get("edited_source_class"))
        .and_then(Value::as_str);
    let verified = prov
        .and_then(|p| p.get("verified_by"))
        .and_then(Value::as_str);
    memory_trust_class(Some(status), Some(&source_class), edited, verified)
}

pub fn lesson_trust_class(memory: &Map<String, Value>) -> &'static str {
    let prov = memory.get("provenance").and_then(Value::as_object);
    let status = memory.get("status").and_then(Value::as_str);
    let source_class = prov
        .and_then(|p| p.get("source_class"))
        .and_then(Value::as_str);
    let edited = prov
        .and_then(|p| p.get("edited_source_class"))
        .and_then(Value::as_str);
    let verified = prov
        .and_then(|p| p.get("verified_by"))
        .and_then(Value::as_str);
    memory_trust_class(status, source_class, edited, verified)
}

pub fn bounded_text(
    value: &Value,
    field: &str,
    max_chars: usize,
    allow_blank: bool,
    single_line: bool,
) -> Result<String, ContractError> {
    let Some(s) = value.as_str() else {
        return Err(ContractError::bad_request(
            format!("{field} must be a string"),
            field,
        ));
    };
    if !allow_blank && s.trim().is_empty() {
        return Err(ContractError::bad_request(
            format!("{field} must not be empty"),
            field,
        ));
    }
    if s.chars().count() > max_chars {
        return Err(ContractError::bad_request(
            format!(
                "{field} exceeds the {}-character limit",
                format_commas(max_chars)
            ),
            field,
        ));
    }
    if single_line && (s.contains('\n') || s.contains('\r')) {
        return Err(ContractError::bad_request(
            format!("{field} must be a single line"),
            field,
        ));
    }
    Ok(s.to_string())
}

pub fn normalize_memory_verdict(value: &Value) -> Result<Map<String, Value>, ContractError> {
    let Some(obj) = value.as_object() else {
        return Err(ContractError::bad_request(
            "verdict must be {result, evidence}",
            "verdict",
        ));
    };
    if obj.len() != 2 || !obj.contains_key("result") || !obj.contains_key("evidence") {
        return Err(ContractError::bad_request(
            "verdict must be {result, evidence}",
            "verdict",
        ));
    }
    let result_val = obj.get("result").and_then(Value::as_str).unwrap_or("");
    if !MEMORY_VERDICTS.contains(&result_val) {
        return Err(ContractError::bad_request(
            format!(
                "verdict.result must be one of {}",
                MEMORY_VERDICTS.join(", ")
            ),
            "verdict",
        ));
    }
    let evidence = bounded_text(
        &obj["evidence"],
        "verdict.evidence",
        MEMORY_POINTER_MAX_CHARS,
        false,
        false,
    )?;
    let mut out = Map::new();
    out.insert("result".into(), Value::String(result_val.to_string()));
    out.insert("evidence".into(), Value::String(evidence));
    Ok(out)
}

pub fn normalize_memory_tags(
    tags: &Value,
    allow_none: bool,
    field: &str,
) -> Result<Option<Vec<String>>, ContractError> {
    if tags.is_null() {
        return Ok(if allow_none { None } else { Some(Vec::new()) });
    }
    let Some(arr) = tags.as_array() else {
        return Err(ContractError::bad_request(
            format!("{field} must be an array of strings"),
            field,
        ));
    };
    if arr.len() > MEMORY_TAG_MAX_ITEMS {
        return Err(ContractError::bad_request(
            format!("{field} exceeds the {MEMORY_TAG_MAX_ITEMS}-item limit"),
            field,
        ));
    }
    let mut normalized = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for (index, tag) in arr.iter().enumerate() {
        let item_field = format!("{field}[{index}]");
        let value = bounded_text(tag, &item_field, MEMORY_TAG_MAX_CHARS, false, true)?;
        if value.contains(',') {
            return Err(ContractError::bad_request(
                format!("{item_field} must not contain a comma"),
                field,
            ));
        }
        if !seen.insert(value.clone()) {
            return Err(ContractError::bad_request(
                format!("{field} contains duplicate value {}", py_repr_str(&value)),
                field,
            ));
        }
        normalized.push(value);
    }
    Ok(Some(normalized))
}

pub struct NormalizedPayload {
    pub name: String,
    pub description: String,
    pub body: String,
    pub tags: Option<Vec<String>>,
    pub scope: String,
}

pub fn normalize_memory_payload(
    name: &Value,
    description: &Value,
    body: &Value,
    tags: &Value,
    scope: &Value,
    allow_tags_none: bool,
) -> Result<NormalizedPayload, ContractError> {
    let normalized_name = bounded_text(name, "name", MEMORY_NAME_MAX_CHARS, false, true)?;
    let normalized_description = bounded_text(
        description,
        "description",
        MEMORY_DESCRIPTION_MAX_CHARS,
        true,
        true,
    )?;
    let normalized_body = bounded_text(body, "body", MEMORY_BODY_MAX_CHARS, true, false)?;
    let normalized_tags = normalize_memory_tags(tags, allow_tags_none, "tags")?;
    let Some(scope_str) = scope.as_str() else {
        return Err(ContractError::bad_request(
            "scope must be 'global' or 'project'",
            "scope",
        ));
    };
    if scope_str != "global" && scope_str != "project" {
        return Err(ContractError::bad_request(
            "scope must be 'global' or 'project'",
            "scope",
        ));
    }
    Ok(NormalizedPayload {
        name: normalized_name,
        description: normalized_description,
        body: normalized_body,
        tags: normalized_tags,
        scope: scope_str.to_string(),
    })
}

pub fn normalize_memory_trigger(trigger: &Value) -> Result<String, ContractError> {
    let text = bounded_text(trigger, "trigger", MEMORY_TRIGGER_MAX_CHARS, true, true)?;
    Ok(text.trim().to_string())
}

pub fn normalize_superseded_by(
    value: &Value,
    field: &str,
) -> Result<Map<String, Value>, ContractError> {
    let Some(obj) = value.as_object() else {
        return Err(ContractError::bad_request(
            format!("{field} must be an object"),
            field,
        ));
    };
    if obj.is_empty() {
        return Err(ContractError::bad_request(
            format!("{field} must be an object"),
            field,
        ));
    }
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let shape: &[&str] = if keys == ["item_id"] {
        &["item_id"]
    } else if keys == ["at", "conversation_id", "turn_id"] {
        &["conversation_id", "turn_id", "at"]
    } else if keys == ["evidence"] {
        &["evidence"]
    } else {
        return Err(ContractError::bad_request(
            format!(
                "{field} must be exactly one of {{item_id}}, \
                 {{conversation_id, turn_id, at}} or {{evidence}}"
            ),
            field,
        ));
    };
    let mut out = Map::new();
    for &key in shape {
        let val = bounded_text(
            &obj[key],
            &format!("{field}.{key}"),
            MEMORY_POINTER_MAX_CHARS,
            false,
            false,
        )?;
        out.insert(key.to_string(), Value::String(val));
    }
    Ok(out)
}

fn json_is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
    }
}

pub fn normalize_memory_lifecycle(
    updates: &Map<String, Value>,
) -> Result<Map<String, Value>, ContractError> {
    let status = updates.get("status").and_then(Value::as_str).unwrap_or("");
    if !MEMORY_STATUSES.contains(&status) {
        return Err(ContractError::bad_request(
            format!("status must be one of {}", MEMORY_STATUSES.join(", ")),
            "status",
        ));
    }
    if status == "active" {
        if json_is_truthy(updates.get("status_reason"))
            || json_is_truthy(updates.get("superseded_by"))
        {
            return Err(ContractError::bad_request(
                "An active lesson has no status_reason or superseded_by",
                "status",
            ));
        }
        let mut out = Map::new();
        out.insert("status".into(), Value::String("active".into()));
        out.insert("status_reason".into(), Value::Null);
        out.insert("superseded_by".into(), Value::Null);
        return Ok(out);
    }
    let reason = updates
        .get("status_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !MEMORY_STATUS_REASONS.contains(&reason) {
        return Err(ContractError::bad_request(
            format!(
                "status_reason must be one of {}",
                MEMORY_STATUS_REASONS.join(", ")
            ),
            "status_reason",
        ));
    }
    let Some(superseded) = updates.get("superseded_by").filter(|v| !v.is_null()) else {
        return Err(ContractError::bad_request(
            format!(
                "A {status} lesson needs superseded_by: the item, owner Turn or \
                 evidence that replaced it"
            ),
            "superseded_by",
        ));
    };
    let pointer = normalize_superseded_by(superseded, "superseded_by")?;
    let mut out = Map::new();
    out.insert("status".into(), Value::String(status.to_string()));
    out.insert("status_reason".into(), Value::String(reason.to_string()));
    out.insert("superseded_by".into(), Value::Object(pointer));
    Ok(out)
}

pub fn normalize_memory_updates(updates: &Value) -> Result<Map<String, Value>, ContractError> {
    let Some(obj) = updates.as_object() else {
        return Err(ContractError::bad_request(
            "updates must be an object",
            "updates",
        ));
    };
    let mut normalized = obj.clone();
    let text_limits = [
        ("name", MEMORY_NAME_MAX_CHARS, false, true),
        ("description", MEMORY_DESCRIPTION_MAX_CHARS, true, true),
        ("body", MEMORY_BODY_MAX_CHARS, true, false),
    ];
    for (field, limit, allow_blank, single_line) in text_limits {
        if let Some(val) = normalized.get(field) {
            let cleaned = bounded_text(val, field, limit, allow_blank, single_line)?;
            normalized.insert(field.to_string(), Value::String(cleaned));
        }
    }
    if let Some(tags) = normalized.get("tags") {
        let cleaned = normalize_memory_tags(tags, false, "tags")?.unwrap_or_default();
        normalized.insert(
            "tags".to_string(),
            Value::Array(cleaned.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(trigger) = normalized.get("trigger") {
        let cleaned = normalize_memory_trigger(trigger)?;
        normalized.insert("trigger".to_string(), Value::String(cleaned));
    }
    for field in ["requires_bins", "requires_env"] {
        if let Some(val) = normalized.get(field) {
            let cleaned = normalize_memory_tags(val, false, field)?.unwrap_or_default();
            normalized.insert(
                field.to_string(),
                Value::Array(cleaned.into_iter().map(Value::String).collect()),
            );
        }
    }
    if let Some(enabled) = normalized.get("enabled") {
        if !enabled.is_boolean() {
            return Err(ContractError::bad_request(
                "enabled must be a boolean",
                "enabled",
            ));
        }
    }
    if let Some(sensitive) = normalized.get("sensitive") {
        if !sensitive.is_boolean() {
            return Err(ContractError::bad_request(
                "sensitive must be a boolean",
                "sensitive",
            ));
        }
    }
    if normalized.contains_key("status")
        || normalized.contains_key("status_reason")
        || normalized.contains_key("superseded_by")
    {
        let lifecycle = normalize_memory_lifecycle(&normalized)?;
        for (k, v) in lifecycle {
            normalized.insert(k, v);
        }
    }
    normalized.shift_remove("provenance");
    Ok(normalized)
}

pub fn validate_memory_id(memory_id: &Value, field: &str) -> Result<String, ContractError> {
    let value = bounded_text(memory_id, field, MEMORY_ID_MAX_CHARS, false, false)?;
    if value.len() > MEMORY_ID_MAX_BYTES {
        return Err(ContractError::bad_request(
            format!("{field} exceeds the {MEMORY_ID_MAX_BYTES}-byte UTF-8 limit"),
            field,
        ));
    }
    if value.contains('\0')
        || value.contains('/')
        || value.contains('\\')
        || value == "."
        || value == ".."
    {
        return Err(ContractError::bad_request(
            format!("{field} must be a filesystem basename"),
            field,
        ));
    }
    Ok(value)
}

pub fn normalize_merge_memory_ids(memory_ids: &Value) -> Result<Vec<String>, ContractError> {
    let Some(arr) = memory_ids.as_array() else {
        return Err(ContractError::bad_request(
            "memory_ids must be an array of memory IDs",
            "memory_ids",
        ));
    };
    if arr.len() < 2 {
        return Err(ContractError::bad_request(
            "merge_memories requires at least 2 memory IDs",
            "memory_ids",
        ));
    }
    if arr.len() > MEMORY_MERGE_MAX_ITEMS {
        return Err(ContractError::bad_request(
            format!("merge_memories accepts at most {MEMORY_MERGE_MAX_ITEMS} memory IDs"),
            "memory_ids",
        ));
    }
    let mut normalized = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for (index, item) in arr.iter().enumerate() {
        let id = validate_memory_id(item, &format!("memory_ids[{index}]"))?;
        seen.insert(id.clone());
        normalized.push(id);
    }
    if seen.len() != normalized.len() {
        return Err(ContractError::bad_request(
            "memory_ids must be unique",
            "memory_ids",
        ));
    }
    Ok(normalized)
}

pub fn normalize_memory_search(
    query: &Value,
    top_k: &Value,
) -> Result<(String, i64), ContractError> {
    let normalized_query =
        bounded_text(query, "query", MEMORY_SEARCH_QUERY_MAX_CHARS, true, false)?;
    let Some(k) = top_k.as_i64() else {
        return Err(ContractError::bad_request(
            "top_k must be an integer",
            "top_k",
        ));
    };
    let clamped = k.clamp(MEMORY_SEARCH_TOP_K_MIN, MEMORY_SEARCH_TOP_K_MAX);
    Ok((normalized_query, clamped))
}

pub fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trust_class_derivation() {
        assert_eq!(
            memory_trust_class(None, Some("owner_stated"), None, None),
            "owner-stated"
        );
        assert_eq!(
            memory_trust_class(
                Some("active"),
                Some("agent_report"),
                Some("owner_stated"),
                None
            ),
            "verified"
        );
        assert_eq!(
            memory_trust_class(
                Some("active"),
                Some("agent_report"),
                None,
                Some("accepted_result")
            ),
            "verified"
        );
        assert_eq!(
            memory_trust_class(Some("active"), Some("agent_report"), None, None),
            "inferred"
        );
        assert_eq!(
            memory_trust_class(Some("disproved"), Some("owner_stated"), None, None),
            "disproved"
        );
        assert_eq!(
            memory_trust_class(Some("superseded"), Some("owner_stated"), None, None),
            "disproved"
        );
        // Unknown non-active status falls back to inferred, not owner-stated.
        assert_eq!(
            memory_trust_class(Some("draft"), Some("owner_stated"), None, None),
            "inferred"
        );
        // Empty status defaults to active; owner_confirmed and legacy_import map to verified.
        assert_eq!(
            memory_trust_class(Some(""), Some("owner_confirmed"), None, None),
            "verified"
        );
        assert_eq!(
            memory_trust_class(Some("active"), Some("legacy_import"), None, None),
            "verified"
        );

        // Context item trust derives from provenance.source_class first, falling back to write path.
        let manual = json!({"source": "manual"}).as_object().unwrap().clone();
        assert_eq!(context_item_trust_class(&manual), "owner-stated");
        let assistant = json!({"source": "assistant"}).as_object().unwrap().clone();
        assert_eq!(context_item_trust_class(&assistant), "inferred");
        let legacy = json!({"source": "legacy_migration"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(context_item_trust_class(&legacy), "verified");
        let overridden = json!({
            "source": "assistant",
            "provenance": {"source_class": "owner_stated"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(context_item_trust_class(&overridden), "owner-stated");

        // Lesson trust class reads status + provenance fields.
        let verified_lesson = json!({
            "status": "active",
            "provenance": {"source_class": "agent_report", "verified_by": "accepted_result"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(lesson_trust_class(&verified_lesson), "verified");
    }

    #[test]
    fn payload_and_tag_validation() {
        let err = normalize_memory_tags(&json!(["a,b"]), false, "tags").unwrap_err();
        assert_eq!(err.field.as_deref(), Some("tags"));
        assert!(err.message.contains("comma"));
        let err2 = normalize_memory_tags(&json!(["dup", "dup"]), false, "tags").unwrap_err();
        assert_eq!(err2.message, "tags contains duplicate value 'dup'");
        assert_eq!(truncate_utf8("记记记", 4), "记");
        assert_eq!(format_commas(32_768), "32,768");

        // Tag count boundary and allow_none toggle.
        assert_eq!(normalize_memory_tags(&json!(null), true, "tags"), Ok(None));
        assert_eq!(
            normalize_memory_tags(&json!(null), false, "tags"),
            Ok(Some(Vec::new()))
        );
        let too_many: Vec<Value> = (0..=MEMORY_TAG_MAX_ITEMS)
            .map(|i| json!(format!("t{i}")))
            .collect();
        assert_eq!(
            normalize_memory_tags(&Value::Array(too_many), false, "tags"),
            Err(ContractError::bad_request(
                format!("tags exceeds the {MEMORY_TAG_MAX_ITEMS}-item limit"),
                "tags",
            ))
        );

        // Single-line and scope boundaries in payload normalization.
        assert_eq!(
            normalize_memory_payload(
                &json!("line1\nline2"),
                &json!("desc"),
                &json!("body"),
                &json!([]),
                &json!("global"),
                false,
            )
            .err(),
            Some(ContractError::bad_request(
                "name must be a single line",
                "name",
            ))
        );
        assert_eq!(
            normalize_memory_payload(
                &json!("Valid"),
                &json!("desc"),
                &json!("body"),
                &json!([]),
                &json!("workspace"),
                false,
            )
            .err(),
            Some(ContractError::bad_request(
                "scope must be 'global' or 'project'",
                "scope",
            ))
        );
    }

    #[test]
    fn verdict_lifecycle_updates_and_memory_id_enforce_exact_boundaries() {
        // Verdict validation.
        let ok_verdict =
            normalize_memory_verdict(&json!({"result": "confirmed", "evidence": "passed"}))
                .unwrap();
        assert_eq!(ok_verdict["result"], "confirmed");
        assert_eq!(
            normalize_memory_verdict(&json!({"result": "maybe", "evidence": "x"})),
            Err(ContractError::bad_request(
                "verdict.result must be one of confirmed, contradicted",
                "verdict",
            ))
        );
        assert_eq!(
            normalize_memory_verdict(&json!({"result": "confirmed", "evidence": "x", "extra": 1})),
            Err(ContractError::bad_request(
                "verdict must be {result, evidence}",
                "verdict",
            ))
        );

        // Lifecycle transitions: active rejects status_reason/superseded_by; disproved/superseded require both.
        let active_with_reason = json!({"status": "active", "status_reason": "stale"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            normalize_memory_lifecycle(&active_with_reason),
            Err(ContractError::bad_request(
                "An active lesson has no status_reason or superseded_by",
                "status",
            ))
        );
        let disproved_missing_ptr = json!({"status": "disproved", "status_reason": "disproved"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            normalize_memory_lifecycle(&disproved_missing_ptr)
                .unwrap_err()
                .field
                .as_deref(),
            Some("superseded_by")
        );
        let bad_ptr_shape = json!({
            "status": "superseded",
            "status_reason": "stale",
            "superseded_by": {"item_id": "new-1", "evidence": "extra"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            normalize_memory_lifecycle(&bad_ptr_shape)
                .unwrap_err()
                .field
                .as_deref(),
            Some("superseded_by")
        );
        let valid_turn_ptr = json!({
            "status": "superseded",
            "status_reason": "conflicts_with_owner_decision",
            "superseded_by": {
                "conversation_id": "c-1",
                "turn_id": "t-2",
                "at": "2026-12-01T00:00:00Z"
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let norm_lc = normalize_memory_lifecycle(&valid_turn_ptr).unwrap();
        assert_eq!(norm_lc["status"], "superseded");
        assert_eq!(norm_lc["superseded_by"]["turn_id"], "t-2");

        // Updates strip caller-supplied provenance and enforce boolean flags.
        let norm_upd = normalize_memory_updates(&json!({
            "trigger": "  on build  ",
            "enabled": true,
            "sensitive": false,
            "provenance": {"source_class": "owner_stated"}
        }))
        .unwrap();
        assert_eq!(norm_upd["trigger"], "on build");
        assert!(!norm_upd.contains_key("provenance"));
        assert_eq!(
            normalize_memory_updates(&json!({"enabled": "yes"})),
            Err(ContractError::bad_request(
                "enabled must be a boolean",
                "enabled",
            ))
        );
        assert_eq!(
            normalize_memory_updates(&json!({"sensitive": 1})),
            Err(ContractError::bad_request(
                "sensitive must be a boolean",
                "sensitive",
            ))
        );

        // Memory ID rejects path traversal, null bytes, and >255 UTF-8 byte lengths.
        for bad_id in [".", "..", "a/b", "a\\b", "bad\0id"] {
            assert_eq!(
                validate_memory_id(&json!(bad_id), "memory_id"),
                Err(ContractError::bad_request(
                    "memory_id must be a filesystem basename",
                    "memory_id",
                ))
            );
        }
        // 86 CJK chars = 258 UTF-8 bytes (<255 chars, >255 bytes).
        assert_eq!(
            validate_memory_id(&json!("记".repeat(86)), "memory_id"),
            Err(ContractError::bad_request(
                "memory_id exceeds the 255-byte UTF-8 limit",
                "memory_id",
            ))
        );

        // Merge IDs require 2..=32 unique valid IDs.
        assert_eq!(
            normalize_merge_memory_ids(&json!(["only_one"])),
            Err(ContractError::bad_request(
                "merge_memories requires at least 2 memory IDs",
                "memory_ids",
            ))
        );
        assert_eq!(
            normalize_merge_memory_ids(&json!(["a", "a"])),
            Err(ContractError::bad_request(
                "memory_ids must be unique",
                "memory_ids",
            ))
        );
        assert_eq!(
            normalize_merge_memory_ids(&json!(["a", "b"])),
            Ok(vec!["a".to_owned(), "b".to_owned()])
        );
    }

    #[test]
    fn search_clamping() {
        assert_eq!(
            normalize_memory_search(&json!("hi"), &json!(0)).unwrap(),
            ("hi".into(), 1)
        );
        assert_eq!(
            normalize_memory_search(&json!("hi"), &json!(999)).unwrap(),
            ("hi".into(), 50)
        );
        assert_eq!(
            normalize_memory_search(&json!("hi"), &json!(true)),
            Err(ContractError::bad_request(
                "top_k must be an integer",
                "top_k",
            ))
        );
        assert_eq!(
            normalize_memory_search(&json!(123), &json!(10)),
            Err(ContractError::bad_request(
                "query must be a string",
                "query"
            ))
        );
    }
}
