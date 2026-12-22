//! Pure-Rust storage domain logic, record assembly, eligibility, CRUD transforms,
//! snapshot serialization/merging, and direct filesystem memory scanning.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::Utc;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;
use uuid::Uuid;

use crate::contracts::{
    normalize_memory_payload, normalize_memory_tags, normalize_memory_trigger,
    normalize_memory_updates, normalize_merge_memory_ids, truncate_utf8, validate_memory_id,
    ContractError, MEMORY_BODY_MAX_CHARS, MEMORY_FRONTMATTER_READ_MAX_CHARS,
    MEMORY_GENERATED_ID_MAX_BYTES, MEMORY_SEARCH_TOP_K_MAX, MEMORY_SOURCE_CLASSES,
};
use crate::frontmatter::{
    build_frontmatter, coerce_str_list, extract_package_metadata, parse_frontmatter,
    parse_openai_yaml_policy, value_to_py_str,
};
use crate::fs_util;
use crate::redact::{refusal_message, secret_findings};

pub const GLOBAL_MEMORY_SUBDIR: &str = ".tofu/skills/global";
pub const PROJECT_MEMORY_SUBDIR: &str = ".tofu/memories";
pub const LEGACY_PROJECT_MEMORY_SUBDIR: &str = ".tofu/skills";
pub const PROJECT_SKILLS_SUBDIR: &str = ".tofu/skills";
pub const SERVER_GLOBAL_MEMORY_SUBPATH: &str = "memories/global";
pub const SERVER_GLOBAL_SKILLS_SUBPATH: &str = "skills/global";
pub const MIN_DESCRIPTION_LENGTH: usize = 20;
pub const MEMORY_MUTATION_LOCK_SHARDS: u32 = 16;
pub const SNAPSHOT_SCHEMA: i64 = 1;

pub const MEMORY_RETRIEVAL_RECORD_KEYS: &[&str] = &[
    "id",
    "name",
    "description",
    "trigger",
    "enabled",
    "tags",
    "scope",
    "filepath",
    "is_package",
    "package_dir",
    "eligible",
];

pub const CONTENT_KEYS: &[&str] = &["name", "description", "trigger", "body", "tags"];
pub const UPDATABLE_KEYS: &[&str] = &[
    "name",
    "description",
    "trigger",
    "body",
    "tags",
    "enabled",
    "requires_bins",
    "requires_env",
    "sensitive",
    "status",
    "status_reason",
    "superseded_by",
];

static NON_ID_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\w\s-]").expect("valid NON_ID_CHARS_RE"));
static WS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid WS_RUN_RE"));

pub fn now_iso_utc() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn py_title(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut previous_cased = false;
    for ch in input.chars() {
        let is_cased = ch.is_alphabetic();
        if is_cased {
            if !previous_cased {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
            } else {
                for lo in ch.to_lowercase() {
                    out.push(lo);
                }
            }
            previous_cased = true;
        } else {
            out.push(ch);
            previous_cased = false;
        }
    }
    out
}

pub fn is_active_lesson(memory: &Map<String, Value>) -> bool {
    match memory.get("status") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || s == "active",
        _ => false,
    }
}

pub fn is_applicable_lesson(memory: &Map<String, Value>) -> bool {
    let enabled = memory.get("enabled").map(json_truthy).unwrap_or(true);
    let eligible = memory.get("eligible").map(json_truthy).unwrap_or(true);
    let sensitive = memory.get("sensitive").map(json_truthy).unwrap_or(false);
    enabled && eligible && is_active_lesson(memory) && !sensitive
}

pub fn is_eligible_memory(memory: &Map<String, Value>, include_packages: bool) -> bool {
    if memory.get("is_package").map(json_truthy).unwrap_or(false) {
        let enabled = memory.get("enabled").map(json_truthy).unwrap_or(true);
        let eligible = memory.get("eligible").map(json_truthy).unwrap_or(true);
        return include_packages && enabled && eligible;
    }
    is_applicable_lesson(memory)
}

fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn lifecycle_from_meta(meta: &Map<String, Value>) -> Map<String, Value> {
    let raw_status = meta
        .get("status")
        .filter(|v| !v.is_null() && json_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_default();
    let status = if raw_status.trim().is_empty() {
        "active".to_string()
    } else {
        raw_status.trim().to_string()
    };

    let mut out = Map::new();
    out.insert("status".into(), Value::String(status));
    let reason = meta
        .get("status_reason")
        .filter(|v| !v.is_null() && json_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_default();
    out.insert("status_reason".into(), Value::String(reason));

    for key in ["superseded_by", "provenance"] {
        let mut clean = Map::new();
        if let Some(Value::Object(obj)) = meta.get(key) {
            for (k, v) in obj {
                if v.is_null() || v.is_string() || v.is_number() || v.is_boolean() {
                    clean.insert(k.clone(), v.clone());
                }
            }
        }
        out.insert(key.into(), Value::Object(clean));
    }

    out.insert(
        "sensitive".into(),
        Value::Bool(meta.get("sensitive") == Some(&Value::Bool(true))),
    );

    let mut recurrences = Map::new();
    if let Some(Value::Object(obj)) = meta.get("recurrences") {
        for (k, v) in obj {
            recurrences.insert(k.clone(), Value::String(value_to_py_str(v)));
        }
    }
    out.insert("recurrences".into(), Value::Object(recurrences));
    out
}

pub fn validate_memory_record_view(record_view: &str, include_body: bool) -> Result<(), String> {
    if record_view != "complete" && record_view != "retrieval" {
        return Err("record_view must be 'complete' or 'retrieval'".into());
    }
    if record_view == "retrieval" && include_body {
        return Err("record_view='retrieval' requires include_body=False".into());
    }
    Ok(())
}

pub fn project_memory_record(memory: &Map<String, Value>, record_view: &str) -> Map<String, Value> {
    if record_view == "complete" {
        return memory.clone();
    }
    let mut record = Map::new();
    for &key in MEMORY_RETRIEVAL_RECORD_KEYS {
        if let Some(v) = memory.get(key) {
            record.insert(key.to_string(), v.clone());
        }
    }
    if !is_active_lesson(memory) {
        if let Some(v) = memory.get("status") {
            record.insert("status".into(), v.clone());
        }
    }
    if memory.get("sensitive").map(json_truthy).unwrap_or(false) {
        record.insert("sensitive".into(), Value::Bool(true));
    }
    record
}

/// Check whether a binary exists on the supplied `PATH` string.
pub fn which_on_path(binary: &str, path_env: &str) -> bool {
    if binary.is_empty() {
        return false;
    }
    let bin_path = Path::new(binary);
    if bin_path.components().count() > 1 {
        return is_executable_file(bin_path);
    }
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

pub fn current_python_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

/// Check runtime eligibility gates (`always`, `requires_bins`, `requires_any_bins`,
/// `requires_env`, `requires_os`) against explicit environment inputs.
pub fn check_memory_eligible(
    mem: &Map<String, Value>,
    path_env: &str,
    env_present: &HashSet<String>,
    platform: &str,
) -> (bool, Vec<String>) {
    if mem.get("always").map(json_truthy).unwrap_or(false) {
        return (true, Vec::new());
    }
    let mut reasons = Vec::new();
    for binary in coerce_str_list(mem.get("requires_bins")) {
        if !which_on_path(&binary, path_env) {
            reasons.push(format!("binary `{binary}` not found on PATH"));
        }
    }
    let any_bins = coerce_str_list(mem.get("requires_any_bins"));
    if !any_bins.is_empty() && !any_bins.iter().any(|b| which_on_path(b, path_env)) {
        reasons.push(format!("none of `{}` found on PATH", any_bins.join("`/`")));
    }
    for var in coerce_str_list(mem.get("requires_env")) {
        if !env_present.contains(&var) {
            reasons.push(format!("env var `{var}` not set"));
        }
    }
    let required_os = coerce_str_list(mem.get("requires_os"));
    if !required_os.is_empty() && !required_os.iter().any(|o| o == platform) {
        let repr_list: Vec<String> = required_os
            .iter()
            .map(|o| crate::contracts::py_repr_str(o))
            .collect();
        reasons.push(format!(
            "requires OS in [{}]; current={platform}",
            repr_list.join(", ")
        ));
    }
    (reasons.is_empty(), reasons)
}

pub fn assemble_memory_record(
    meta: &Map<String, Value>,
    body: &str,
    filepath: &str,
    scope: &str,
    package_dir: Option<&str>,
    memory_id_override: Option<&str>,
    catalog_id: &str,
    origin: Option<&Map<String, Value>>,
    sidecar_allow_implicit: Option<bool>,
) -> Map<String, Value> {
    let memory_id = match memory_id_override {
        Some(ov) if !ov.is_empty() => ov.to_string(),
        _ => Path::new(filepath)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string(),
    };

    let pkg_meta = extract_package_metadata(meta);
    let legacy_bins = coerce_str_list(meta.get("requires_bins"));
    let legacy_env = coerce_str_list(meta.get("requires_env"));
    let legacy_tools = coerce_str_list(meta.get("requires_tools"));

    let implicit = match meta.get("allow_implicit_invocation") {
        Some(Value::Bool(b)) => Some(*b),
        _ => {
            if package_dir.is_some() {
                sidecar_allow_implicit
            } else {
                None
            }
        }
    };
    let allow_implicit = implicit.unwrap_or(true);

    let default_name = py_title(&memory_id.replace(['_', '-'], " "));
    let name = meta
        .get("name")
        .filter(|v| !v.is_null() && json_truthy(v))
        .map(value_to_py_str)
        .unwrap_or(default_name);
    let description = meta
        .get("description")
        .filter(|v| !v.is_null() && json_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_default();
    let trigger = meta
        .get("trigger")
        .filter(|v| !v.is_null() && json_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_default();
    let enabled = meta.get("enabled").cloned().unwrap_or(Value::Bool(true));

    let str_arr = |v: Vec<String>| Value::Array(v.into_iter().map(Value::String).collect());
    let origin_str = |key: &str, limit: usize| -> String {
        origin
            .and_then(|o| o.get(key))
            .filter(|v| !v.is_null() && json_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default()
            .chars()
            .take(limit)
            .collect()
    };

    let mut mem = Map::new();
    mem.insert("id".into(), Value::String(memory_id));
    mem.insert("name".into(), Value::String(name));
    mem.insert("description".into(), Value::String(description));
    mem.insert("trigger".into(), Value::String(trigger));
    mem.insert("enabled".into(), enabled);
    mem.insert("tags".into(), str_arr(coerce_str_list(meta.get("tags"))));
    mem.insert(
        "requires_bins".into(),
        if !legacy_bins.is_empty() {
            str_arr(legacy_bins)
        } else {
            pkg_meta["requires_bins"].clone()
        },
    );
    mem.insert(
        "requires_any_bins".into(),
        pkg_meta["requires_any_bins"].clone(),
    );
    mem.insert(
        "requires_env".into(),
        if !legacy_env.is_empty() {
            str_arr(legacy_env)
        } else {
            pkg_meta["requires_env"].clone()
        },
    );
    mem.insert(
        "requires_tools".into(),
        if !legacy_tools.is_empty() {
            str_arr(legacy_tools)
        } else {
            pkg_meta["requires_tools"].clone()
        },
    );
    mem.insert("requires_os".into(), pkg_meta["requires_os"].clone());
    mem.insert(
        "allow_implicit_invocation".into(),
        Value::Bool(allow_implicit),
    );
    mem.insert("always".into(), pkg_meta["always"].clone());
    mem.insert("homepage".into(), pkg_meta["homepage"].clone());
    mem.insert("primary_env".into(), pkg_meta["primary_env"].clone());
    mem.insert("install_specs".into(), pkg_meta["install_specs"].clone());
    mem.insert(
        "created".into(),
        meta.get("created")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    mem.insert(
        "updated".into(),
        meta.get("updated")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    mem.insert("scope".into(), Value::String(scope.to_string()));
    mem.insert("body".into(), Value::String(body.trim().to_string()));
    mem.insert("filepath".into(), Value::String(filepath.to_string()));
    let is_pkg = package_dir.map(|p| !p.is_empty()).unwrap_or(false);
    mem.insert("is_package".into(), Value::Bool(is_pkg));
    mem.insert(
        "package_dir".into(),
        Value::String(package_dir.unwrap_or("").to_string()),
    );
    mem.insert("catalog_id".into(), Value::String(catalog_id.to_string()));
    mem.insert(
        "source_revision".into(),
        Value::String(origin_str("source_revision", 128)),
    );
    mem.insert(
        "source_registry".into(),
        Value::String(origin_str("source_registry", 64)),
    );
    mem.insert(
        "source_url".into(),
        Value::String(origin_str("source_url", 2_048)),
    );
    mem.insert(
        "content_sha256".into(),
        Value::String(origin_str("content_sha256", 64)),
    );

    if !is_pkg {
        for (k, v) in lifecycle_from_meta(meta) {
            mem.insert(k, v);
        }
    } else {
        mem.insert("status".into(), Value::String("active".into()));
        mem.insert("status_reason".into(), Value::String(String::new()));
        mem.insert("superseded_by".into(), Value::Object(Map::new()));
        mem.insert("provenance".into(), Value::Object(Map::new()));
        mem.insert("sensitive".into(), Value::Bool(false));
        mem.insert("recurrences".into(), Value::Object(Map::new()));
    }
    mem
}

/// Serialize a memory dict into frontmatter + markdown body, returning `(content, updated_iso)`.
pub fn serialize_memory_markdown(mem: &Map<String, Value>, now: Option<&str>) -> (String, String) {
    let stamp = now.map(str::to_string).unwrap_or_else(now_iso_utc);
    let mut meta = Map::new();
    meta.insert(
        "name".into(),
        mem.get("name")
            .cloned()
            .unwrap_or_else(|| Value::String("Untitled Memory".into())),
    );
    meta.insert(
        "description".into(),
        mem.get("description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    meta.insert(
        "enabled".into(),
        mem.get("enabled").cloned().unwrap_or(Value::Bool(true)),
    );
    meta.insert(
        "tags".into(),
        mem.get("tags")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    meta.insert(
        "created".into(),
        mem.get("created")
            .cloned()
            .unwrap_or_else(|| Value::String(stamp.clone())),
    );
    meta.insert("updated".into(), Value::String(stamp.clone()));

    for key in ["trigger", "requires_bins", "requires_env"] {
        if let Some(val) = mem.get(key).filter(|v| json_truthy(v)) {
            meta.insert(key.into(), val.clone());
        }
    }
    if mem.get("sensitive").map(json_truthy).unwrap_or(false) {
        meta.insert("sensitive".into(), Value::Bool(true));
    }
    if !is_active_lesson(mem) {
        if let Some(status) = mem.get("status") {
            meta.insert("status".into(), status.clone());
        }
        for key in ["status_reason", "superseded_by"] {
            if let Some(val) = mem.get(key).filter(|v| json_truthy(v)) {
                meta.insert(key.into(), val.clone());
            }
        }
    }
    for key in ["provenance", "recurrences"] {
        if let Some(val) = mem.get(key).filter(|v| json_truthy(v)) {
            meta.insert(key.into(), val.clone());
        }
    }

    let body = mem.get("body").and_then(Value::as_str).unwrap_or("");
    let content = format!("{}\n{}\n", build_frontmatter(&meta), body);
    (content, stamp)
}

/// Generate a filesystem-safe memory ID with room for suffixes and `.md`.
pub fn make_memory_id(name: &str) -> String {
    let lowered = name.to_lowercase();
    let stripped = NON_ID_CHARS_RE.replace_all(&lowered, "");
    let underscored = WS_RUN_RE.replace_all(&stripped, "_");
    let trimmed = underscored.trim_matches('_');
    let bounded = truncate_utf8(trimmed, MEMORY_GENERATED_ID_MAX_BYTES);
    let safe = bounded.trim_end_matches(['_', '-']);
    if safe.is_empty() {
        Uuid::new_v4().simple().to_string()[..8].to_string()
    } else {
        safe.to_string()
    }
}

pub fn collision_memory_id(base_memory_id: &str, counter: usize) -> String {
    let suffix = format!("_{counter}");
    let prefix_budget = MEMORY_GENERATED_ID_MAX_BYTES.saturating_sub(suffix.len());
    let prefix = truncate_utf8(base_memory_id, prefix_budget);
    let prefix = prefix.trim_end_matches(['_', '-']);
    format!("{prefix}{suffix}")
}

pub fn choose_free_memory_id(base_memory_id: &str, entries: &HashSet<String>) -> String {
    for counter in 1..=(entries.len() + 1) {
        let candidate = collision_memory_id(base_memory_id, counter);
        if !entries.contains(&candidate) && !entries.contains(&format!("{candidate}.md")) {
            return candidate;
        }
    }
    collision_memory_id(base_memory_id, entries.len() + 2)
}

pub fn mutation_lock_shard(canonical_path: &str) -> u32 {
    crc32fast::hash(canonical_path.as_bytes()) % MEMORY_MUTATION_LOCK_SHARDS
}

pub fn write_provenance(provenance: Option<&Value>) -> Result<Map<String, Value>, String> {
    let Some(val) = provenance else {
        return Ok(Map::new());
    };
    if val.is_null() {
        return Ok(Map::new());
    }
    let Some(obj) = val.as_object() else {
        return Err("Memory provenance must be an object".into());
    };
    let mut record = Map::new();
    for (k, v) in obj {
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        record.insert(k.clone(), v.clone());
    }
    let sc = record
        .get("source_class")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !MEMORY_SOURCE_CLASSES.contains(&sc) {
        let repr = record
            .get("source_class")
            .map(|v| match v {
                Value::String(s) => crate::contracts::py_repr_str(s),
                Value::Null => "None".into(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "None".into());
        return Err(format!("Unknown memory source class: {repr}"));
    }
    if !record
        .values()
        .all(|v| v.is_string() || v.is_number() || v.is_boolean())
    {
        return Err("Memory provenance values must be scalars".into());
    }
    Ok(record)
}

pub fn edited_provenance(
    target: &Map<String, Value>,
    edit: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(prov)) = target.get("provenance") {
        for (k, v) in prov {
            if !k.starts_with("edited_") {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in edit {
        out.insert(format!("edited_{k}"), v.clone());
    }
    out
}

pub fn recurrence_key(edit: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for key in ["conversation_id", "turn_id"] {
        if let Some(val) = edit.get(key).filter(|v| json_truthy(v)) {
            parts.push(value_to_py_str(val));
        }
    }
    if !parts.is_empty() {
        parts.join("/")
    } else {
        edit.get("at")
            .filter(|v| json_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default()
    }
}

pub fn validated_body_char_limit(limit: &Value) -> Result<usize, ContractError> {
    if let Some(n) = limit.as_i64() {
        if (0..=(MEMORY_BODY_MAX_CHARS as i64)).contains(&n) {
            return Ok(n as usize);
        }
    }
    Err(ContractError::bad_request(
        format!(
            "body_char_limit must be an integer between 0 and {}",
            crate::contracts::format_commas(MEMORY_BODY_MAX_CHARS)
        ),
        "body_char_limit",
    ))
}

#[derive(Debug, Clone)]
pub enum CrudPrepError {
    BadRequest(ContractError),
    Value(String),
}

impl From<ContractError> for CrudPrepError {
    fn from(e: ContractError) -> Self {
        CrudPrepError::BadRequest(e)
    }
}

pub fn refuse_fields_secrets(fields: &Map<String, Value>) -> Result<(), ContractError> {
    let findings = secret_findings(fields);
    if !findings.is_empty() {
        let field = findings[0]
            .split_once(':')
            .map(|(f, _)| f)
            .unwrap_or("body");
        return Err(ContractError::bad_request(
            refusal_message(&findings),
            field,
        ));
    }
    Ok(())
}

/// Validate, secret-scan, auto-derive description, and construct a new memory record.
pub fn prepare_memory_create(
    name: &Value,
    description: &Value,
    body: &Value,
    tags: &Value,
    scope: &Value,
    provenance: Option<&Value>,
    trigger: &Value,
) -> Result<(Map<String, Value>, bool, bool), CrudPrepError> {
    let payload = normalize_memory_payload(name, description, body, tags, scope, false)?;
    let trigger = normalize_memory_trigger(trigger)?;
    let tags_vec = payload.tags.unwrap_or_default();

    let mut scan_fields = Map::new();
    scan_fields.insert("name".into(), Value::String(payload.name.clone()));
    scan_fields.insert(
        "description".into(),
        Value::String(payload.description.clone()),
    );
    scan_fields.insert("trigger".into(), Value::String(trigger.clone()));
    scan_fields.insert("body".into(), Value::String(payload.body.clone()));
    scan_fields.insert(
        "tags".into(),
        Value::Array(tags_vec.iter().cloned().map(Value::String).collect()),
    );
    refuse_fields_secrets(&scan_fields)?;

    let prov = write_provenance(provenance).map_err(CrudPrepError::Value)?;
    let mut final_desc = payload.description;
    let short_desc_warning =
        !final_desc.is_empty() && final_desc.trim().chars().count() < MIN_DESCRIPTION_LENGTH;
    let mut auto_desc = false;
    if final_desc.trim().is_empty() {
        for raw_line in payload.body.split('\n') {
            let line = raw_line.trim().trim_start_matches('#').trim();
            if !line.is_empty() && line.chars().count() >= 10 {
                final_desc = line.chars().take(120).collect();
                auto_desc = true;
                break;
            }
        }
    }

    let record = new_memory_record(
        &payload.name,
        &final_desc,
        &payload.body,
        &tags_vec,
        &payload.scope,
        prov,
        Map::new(),
        &trigger,
    );
    Ok((record, short_desc_warning, auto_desc))
}

pub fn new_memory_record(
    name: &str,
    description: &str,
    body: &str,
    tags: &[String],
    scope: &str,
    provenance: Map<String, Value>,
    recurrences: Map<String, Value>,
    trigger: &str,
) -> Map<String, Value> {
    let now = now_iso_utc();
    let mut mem = Map::new();
    mem.insert("id".into(), Value::String(make_memory_id(name)));
    mem.insert("name".into(), Value::String(name.to_string()));
    mem.insert("description".into(), Value::String(description.to_string()));
    mem.insert("trigger".into(), Value::String(trigger.to_string()));
    mem.insert("enabled".into(), Value::Bool(true));
    mem.insert(
        "tags".into(),
        Value::Array(tags.iter().cloned().map(Value::String).collect()),
    );
    mem.insert("requires_bins".into(), Value::Array(Vec::new()));
    mem.insert("requires_env".into(), Value::Array(Vec::new()));
    mem.insert("created".into(), Value::String(now.clone()));
    mem.insert("updated".into(), Value::String(now));
    mem.insert("body".into(), Value::String(body.to_string()));
    mem.insert("scope".into(), Value::String(scope.to_string()));
    mem.insert("status".into(), Value::String("active".into()));
    mem.insert("status_reason".into(), Value::String(String::new()));
    mem.insert("superseded_by".into(), Value::Object(Map::new()));
    mem.insert("provenance".into(), Value::Object(provenance));
    mem.insert("sensitive".into(), Value::Bool(false));
    mem.insert("recurrences".into(), Value::Object(recurrences));
    mem
}

/// Apply already-validated updates and edit provenance onto a hydrated target memory.
pub fn apply_memory_update(
    target: &Map<String, Value>,
    updates: &Map<String, Value>,
    edit: &Map<String, Value>,
) -> Map<String, Value> {
    let mut updated = target.clone();
    let mut touched = false;
    for &key in UPDATABLE_KEYS {
        if let Some(val) = updates.get(key) {
            updated.insert(key.to_string(), val.clone());
            touched = true;
        }
    }
    if !edit.is_empty() && touched {
        updated.insert(
            "provenance".into(),
            Value::Object(edited_provenance(&updated, edit)),
        );
    }
    updated
}

pub type SupersedeInputs = (String, Map<String, Value>, Map<String, Value>);

/// Validate inputs for `supersede_memory` (before acquiring locks).
pub fn validate_supersede_inputs(
    memory_id: &Value,
    updates: &Value,
    provenance: Option<&Value>,
) -> Result<SupersedeInputs, CrudPrepError> {
    let memory_id = validate_memory_id(memory_id, "memory_id")?;
    let updates = normalize_memory_updates(updates)?;
    let mut extra: Vec<String> = updates
        .keys()
        .filter(|k| !CONTENT_KEYS.contains(&k.as_str()))
        .cloned()
        .collect();
    extra.sort();
    if !extra.is_empty() {
        return Err(CrudPrepError::BadRequest(ContractError::bad_request(
            format!(
                "A new version changes name, description, trigger, body or tags only; not {}",
                extra.join(", ")
            ),
            extra[0].clone(),
        )));
    }
    refuse_fields_secrets(&updates)?;
    let edit = write_provenance(provenance).map_err(CrudPrepError::Value)?;
    if edit.is_empty() {
        return Err(CrudPrepError::Value(
            "A new lesson version needs the write path provenance".into(),
        ));
    }
    Ok((memory_id, updates, edit))
}

/// Build the successor record and mutated predecessor payload for `supersede_memory`.
pub fn build_supersede_successor(
    old: &Map<String, Value>,
    memory_id: &str,
    updates: &Map<String, Value>,
    edit: &Map<String, Value>,
    recurrence: bool,
) -> Result<Map<String, Value>, ContractError> {
    if !is_active_lesson(old) {
        let status = old.get("status").and_then(Value::as_str).unwrap_or("");
        let successor = old
            .get("superseded_by")
            .and_then(Value::as_object)
            .and_then(|m| m.get("item_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let suffix = successor
            .map(|s| format!("; its current version is '{s}'"))
            .unwrap_or_default();
        return Err(ContractError::bad_request(
            format!(
                "Lesson '{memory_id}' is {status}{suffix}. Correct or repeat the current version instead."
            ),
            "memory_id",
        ));
    }
    let mut content = Map::new();
    let mut unchanged = true;
    for &key in CONTENT_KEYS {
        let old_val = old.get(key).cloned().unwrap_or(Value::Null);
        let new_val = updates.get(key).cloned().unwrap_or_else(|| old_val.clone());
        if new_val != old_val {
            unchanged = false;
        }
        content.insert(key.to_string(), new_val);
    }
    if !recurrence && unchanged {
        return Err(ContractError::bad_request(
            "Nothing to correct: the name, description, trigger, body and tags are unchanged",
            "body",
        ));
    }
    let desc_val = match content.get("description") {
        Some(Value::Null) | None => Value::String(String::new()),
        Some(v) => v.clone(),
    };
    let body_val = match content.get("body") {
        Some(Value::Null) | None => Value::String(String::new()),
        Some(v) => v.clone(),
    };
    let tags_val = match content.get("tags") {
        Some(Value::Null) | None => Value::Array(Vec::new()),
        Some(v) => v.clone(),
    };
    let scope_val = old
        .get("scope")
        .cloned()
        .unwrap_or_else(|| Value::String("project".into()));
    let payload = normalize_memory_payload(
        content.get("name").unwrap_or(&Value::Null),
        &desc_val,
        &body_val,
        &tags_val,
        &scope_val,
        false,
    )?;
    let trigger_val = match content.get("trigger") {
        Some(Value::Null) | None => Value::String(String::new()),
        Some(v) => v.clone(),
    };
    let trigger = normalize_memory_trigger(&trigger_val)?;

    let mut recurrences = old
        .get("recurrences")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if recurrence {
        let at = edit
            .get("at")
            .filter(|v| json_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default();
        recurrences.insert(recurrence_key(edit), Value::String(at));
    }

    let mut succ_prov = edit.clone();
    succ_prov.insert("supersedes".into(), Value::String(memory_id.to_string()));
    Ok(new_memory_record(
        &payload.name,
        &payload.description,
        &payload.body,
        &payload.tags.unwrap_or_default(),
        &payload.scope,
        succ_prov,
        recurrences,
        &trigger,
    ))
}

/// Union and validate tags from source memories for `merge_memories`.
pub fn union_merge_tags(sources: &[Map<String, Value>]) -> Result<Vec<String>, ContractError> {
    let mut merged: HashSet<String> = HashSet::new();
    for src in sources {
        match src.get("tags") {
            Some(Value::String(s)) => {
                merged.insert(s.clone());
            }
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        merged.insert(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let mut sorted: Vec<String> = merged.into_iter().collect();
    sorted.sort();
    let arr = Value::Array(sorted.into_iter().map(Value::String).collect());
    Ok(normalize_memory_tags(&arr, false, "tags")?.unwrap_or_default())
}

pub fn validate_merge_inputs(
    memory_ids: &Value,
    name: &Value,
    description: &Value,
    body: &Value,
    tags: &Value,
    scope: &Value,
) -> Result<(Vec<String>, crate::contracts::NormalizedPayload), ContractError> {
    let ids = normalize_merge_memory_ids(memory_ids)?;
    let payload = normalize_memory_payload(name, description, body, tags, scope, true)?;
    Ok((ids, payload))
}

pub fn validate_verification_stamp(
    verification: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut stamp = Map::new();
    for (k, v) in verification {
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        if !(v.is_string() || v.is_number() || v.is_boolean()) {
            return Err("Verification pointers must be scalars".into());
        }
        stamp.insert(format!("verified_{k}"), v.clone());
    }
    Ok(stamp)
}

/// Deduplicated ordered roots list (primary first, then extras).
pub fn iter_roots(project_path: Option<&str>, extra_paths: &[String]) -> Vec<String> {
    let mut roots = Vec::new();
    if let Some(p) = project_path {
        if !p.is_empty() {
            roots.push(p.to_string());
        }
    }
    for p in extra_paths {
        if !p.is_empty() && !roots.iter().any(|r| r == p) {
            roots.push(p.clone());
        }
    }
    roots
}

/// Canonical union-store directory list in collision precedence order.
pub fn iter_memory_store_dirs(
    server_global_skills_dir: &str,
    server_global_memory_dir: &str,
    project_path: Option<&str>,
    extra_paths: &[String],
) -> Vec<(String, String)> {
    let mut dirs = vec![
        (server_global_skills_dir.to_string(), "global".to_string()),
        (server_global_memory_dir.to_string(), "global".to_string()),
    ];
    for root in iter_roots(project_path, extra_paths) {
        let root_path = Path::new(&root);
        dirs.push((
            root_path
                .join(GLOBAL_MEMORY_SUBDIR)
                .to_string_lossy()
                .into_owned(),
            "global".to_string(),
        ));
        dirs.push((
            root_path
                .join(PROJECT_MEMORY_SUBDIR)
                .to_string_lossy()
                .into_owned(),
            "project".to_string(),
        ));
        dirs.push((
            root_path
                .join(LEGACY_PROJECT_MEMORY_SUBDIR)
                .to_string_lossy()
                .into_owned(),
            "project".to_string(),
        ));
    }
    dirs
}

/// Deterministic 32-hex-char snapshot filename stem for `(scope, directory)`.
pub fn snapshot_identity_hex(directory: &str, scope: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scope.as_bytes());
    hasher.update(b"\0");
    hasher.update(directory.as_bytes());
    let digest = hasher.finalize();
    format!("{digest:x}")[..32].to_owned()
}

pub type SnapshotEntryList = Vec<(String, Map<String, Value>)>;

pub fn parse_persisted_snapshot(
    raw_json: &str,
    directory: &str,
    scope: &str,
) -> Option<(SnapshotEntryList, f64)> {
    let doc: Value = serde_json::from_str(raw_json).ok()?;
    let obj = doc.as_object()?;
    if obj.get("schema").and_then(Value::as_i64) != Some(SNAPSHOT_SCHEMA) {
        return None;
    }
    if obj.get("directory").and_then(Value::as_str) != Some(directory) {
        return None;
    }
    if obj.get("scope").and_then(Value::as_str) != Some(scope) {
        return None;
    }
    let keys = obj.get("keys").and_then(Value::as_array)?;
    if keys.len() != MEMORY_RETRIEVAL_RECORD_KEYS.len()
        || keys
            .iter()
            .zip(MEMORY_RETRIEVAL_RECORD_KEYS.iter())
            .any(|(a, &b)| a.as_str() != Some(b))
    {
        return None;
    }
    let walked_at = obj.get("walkedAt").and_then(Value::as_f64)?;
    let raw_entries = obj.get("entries").and_then(Value::as_array)?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for row in raw_entries {
        let pair = row.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let name = pair[0].as_str()?;
        if name.starts_with('.') {
            return None;
        }
        let values = pair[1].as_array()?;
        if values.len() != MEMORY_RETRIEVAL_RECORD_KEYS.len() {
            return None;
        }
        let mut record = Map::new();
        for (&key, val) in MEMORY_RETRIEVAL_RECORD_KEYS.iter().zip(values.iter()) {
            record.insert(key.to_string(), val.clone());
        }
        let pkg_dir = record
            .get("package_dir")
            .and_then(Value::as_str)
            .unwrap_or("");
        let fp = record.get("filepath").and_then(Value::as_str).unwrap_or("");
        let location = if !pkg_dir.is_empty() { pkg_dir } else { fp };
        let expected = Path::new(directory).join(name);
        if Path::new(location) != expected {
            return None;
        }
        entries.push((name.to_string(), record));
    }
    Some((entries, walked_at))
}

pub fn serialize_persisted_snapshot(
    directory: &str,
    scope: &str,
    entries: &[(String, Map<String, Value>)],
    walked_at: f64,
) -> String {
    let rows: Vec<Value> = entries
        .iter()
        .map(|(name, rec)| {
            let vals: Vec<Value> = MEMORY_RETRIEVAL_RECORD_KEYS
                .iter()
                .map(|&k| rec.get(k).cloned().unwrap_or(Value::Null))
                .collect();
            json!([name, vals])
        })
        .collect();
    let doc = json!({
        "schema": SNAPSHOT_SCHEMA,
        "directory": directory,
        "scope": scope,
        "walkedAt": walked_at,
        "keys": MEMORY_RETRIEVAL_RECORD_KEYS,
        "entries": rows,
    });
    serde_json::to_string(&doc).expect("snapshot serialization")
}

/// Merge directory snapshots in precedence order (first ID wins, including packages/disabled).
pub fn merge_listing_snapshots(directories: &[Vec<Map<String, Value>>]) -> Vec<Map<String, Value>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut rows = Vec::new();
    for entries in directories {
        for record in entries {
            let id = record
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !seen.insert(id) {
                continue;
            }
            let enabled = record.get("enabled").map(json_truthy).unwrap_or(false);
            let eligible = record.get("eligible").map(json_truthy).unwrap_or(false);
            let is_pkg = record.get("is_package").map(json_truthy).unwrap_or(false);
            if enabled && eligible && !is_pkg {
                rows.push(record.clone());
            }
        }
    }
    rows
}

/// Extract required env var names from frontmatter metadata (flat or openclaw/clawdbot).
pub fn required_env_keys(meta: &Map<String, Value>) -> Vec<String> {
    if let Some(raw) = meta.get("requires_env") {
        let keys = coerce_str_list(Some(raw));
        if !keys.is_empty() {
            return keys;
        }
    }
    if let Some(Value::Object(md)) = meta.get("metadata") {
        let block = md
            .get("openclaw")
            .filter(|v| !v.is_null() && json_truthy(v))
            .or_else(|| md.get("clawdbot"));
        if let Some(Value::Object(blk)) = block {
            if let Some(Value::Object(req)) = blk.get("requires") {
                if let Some(raw_env) = req.get("env") {
                    return coerce_str_list(Some(raw_env));
                }
            }
        }
    }
    Vec::new()
}

/// Read optional skill-package sidecars (`.catalog_id`, `.skill-origin.json`, `agents/openai.yaml`).
pub fn read_package_sidecars_native(
    package_dir: &Path,
    need_implicit_policy: bool,
) -> (String, Option<Map<String, Value>>, Option<bool>) {
    let mut catalog_id = String::new();
    let marker = package_dir.join(".catalog_id");
    if let Ok(s) = fs_util::read_regular_nofollow_to_string_bounded(&marker, 4_096) {
        let trimmed = s.trim();
        if trimmed.chars().count() <= 128 {
            catalog_id = trimmed.to_string();
        }
    }
    let mut origin = None;
    let origin_path = package_dir.join(".skill-origin.json");
    if let Ok(s) = fs_util::read_regular_nofollow_to_string_bounded(&origin_path, 4_096 * 4) {
        if s.chars().count() <= 4_096 {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&s) {
                origin = Some(map);
            }
        }
    }
    let mut sidecar_implicit = None;
    if need_implicit_policy {
        let openai_yaml = package_dir.join("agents").join("openai.yaml");
        if let Ok(s) = fs_util::read_regular_nofollow_to_string_bounded(&openai_yaml, 4_096) {
            sidecar_implicit = parse_openai_yaml_policy(&s);
        }
    }
    (catalog_id, origin, sidecar_implicit)
}

/// True when a complete memory record has no dynamic runtime requirements (`always` or empty).
pub fn record_is_requirement_free(memory: &Map<String, Value>) -> bool {
    if memory.get("always").map(json_truthy).unwrap_or(false) {
        return true;
    }
    for key in [
        "requires_bins",
        "requires_any_bins",
        "requires_env",
        "requires_os",
    ] {
        if memory.get(key).map(json_truthy).unwrap_or(false) {
            return false;
        }
    }
    true
}

/// Reject mutations targeting an installed skill package.
pub fn guard_not_package(
    target: Option<&Map<String, Value>>,
    memory_id: &str,
    op: &str,
) -> Result<(), ContractError> {
    if let Some(obj) = target {
        if obj.get("is_package").map(json_truthy).unwrap_or(false) {
            return Err(ContractError::bad_request(
                format!(
                    "Cannot {op} '{memory_id}': it is an installed skill package, not a memory. \
                     Skill packages are managed by the user in the Settings → Skills tab; use load_skill to load one."
                ),
                "memory_id",
            ));
        }
    }
    Ok(())
}

/// Compute one sharded mutation lock path for `(filepath, package_dir)`.
pub fn mutation_lock_path(filepath: &str, package_dir: &str) -> String {
    let canonical_path = fs_util::canonical_realpath(filepath);
    let lock_dir = if !package_dir.is_empty() {
        let canon_pkg = fs_util::canonical_realpath(package_dir);
        Path::new(&canon_pkg)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        Path::new(&canonical_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let shard = mutation_lock_shard(&canonical_path);
    lock_dir
        .join(format!(".memory-mutation-{shard:02}"))
        .to_string_lossy()
        .into_owned()
}

/// Compute sorted, unique sharded mutation lock paths for all non-empty record paths.
pub fn mutation_lock_paths(record_paths: &[(String, String)]) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    for (fp, pkg) in record_paths {
        if !fp.is_empty() {
            set.insert(mutation_lock_path(fp, pkg));
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

/// Validate `update_memory` inputs (ID, updates, secret scan, write provenance) in one pass.
pub fn prepare_update_inputs(
    memory_id: &Value,
    updates: &Value,
    provenance: Option<&Value>,
) -> Result<SupersedeInputs, CrudPrepError> {
    let memory_id = validate_memory_id(memory_id, "memory_id")?;
    let updates = normalize_memory_updates(updates)?;
    let mut content = Map::new();
    for &key in CONTENT_KEYS {
        if let Some(v) = updates.get(key) {
            content.insert(key.to_string(), v.clone());
        }
    }
    refuse_fields_secrets(&content)?;
    let edit = write_provenance(provenance).map_err(CrudPrepError::Value)?;
    Ok((memory_id, updates, edit))
}

/// Validate `load_eligible_memories` inputs (`memory_ids` list/cap/dedup + `body_char_limit`).
pub fn prepare_load_eligible_inputs(
    memory_ids: &Value,
    body_char_limit: &Value,
) -> Result<(Vec<String>, usize), CrudPrepError> {
    let arr = memory_ids.as_array().ok_or_else(|| {
        CrudPrepError::BadRequest(ContractError::bad_request(
            "memory_ids must be an array of memory IDs",
            "memory_ids",
        ))
    })?;
    if arr.len() > MEMORY_SEARCH_TOP_K_MAX as usize {
        return Err(CrudPrepError::BadRequest(ContractError::bad_request(
            format!("memory_ids accepts at most {MEMORY_SEARCH_TOP_K_MAX} IDs"),
            "memory_ids",
        )));
    }
    let limit = validated_body_char_limit(body_char_limit)?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered = Vec::with_capacity(arr.len());
    for raw in arr {
        let mid = validate_memory_id(raw, "memory_id")?;
        if seen.insert(mid.clone()) {
            ordered.push(mid);
        }
    }
    Ok((ordered, limit))
}

/// Validate `iter_eligible_memories` inputs (`body_char_limit` + optional `scope`).
pub fn prepare_iter_eligible_inputs(
    body_char_limit: &Value,
    scope: &Value,
) -> Result<usize, CrudPrepError> {
    let limit = validated_body_char_limit(body_char_limit)?;
    match scope {
        Value::Null => Ok(limit),
        Value::String(s) if s == "global" || s == "project" => Ok(limit),
        _ => Err(CrudPrepError::BadRequest(ContractError::bad_request(
            "scope must be 'global', 'project', or None",
            "scope",
        ))),
    }
}

/// Validate `toggle_memory` inputs (`memory_id` + optional bool `enabled`).
pub fn prepare_toggle_inputs(
    memory_id: &Value,
    enabled: &Value,
) -> Result<(String, Option<bool>), CrudPrepError> {
    let mid = validate_memory_id(memory_id, "memory_id")?;
    let flag = match enabled {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => {
            return Err(CrudPrepError::BadRequest(ContractError::bad_request(
                "enabled must be a boolean or null",
                "enabled",
            )))
        }
    };
    Ok((mid, flag))
}

/// Validate `verify_memory` inputs (`memory_id` + verification stamp).
pub fn prepare_verify_inputs(
    memory_id: &Value,
    verification: &Value,
) -> Result<(String, Map<String, Value>), CrudPrepError> {
    let mid = validate_memory_id(memory_id, "memory_id")?;
    let ver = verification
        .as_object()
        .ok_or_else(|| CrudPrepError::Value("verification must be an object".into()))?;
    let stamp = validate_verification_stamp(ver).map_err(CrudPrepError::Value)?;
    Ok((mid, stamp))
}

/// Apply a verification stamp onto an active non-package lesson (returns `None` if inapplicable).
pub fn apply_verify_mutation(
    target: &Map<String, Value>,
    stamp: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    if target.get("is_package").map(json_truthy).unwrap_or(false) || !is_active_lesson(target) {
        return None;
    }
    let mut updated = target.clone();
    let mut prov = target
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in stamp {
        prov.insert(k.clone(), v.clone());
    }
    updated.insert("provenance".into(), Value::Object(prov));
    Some(updated)
}

/// Apply toggle mutation onto a memory record.
pub fn apply_toggle_mutation(
    target: &Map<String, Value>,
    enabled: Option<bool>,
) -> Map<String, Value> {
    let mut updated = target.clone();
    let current = target.get("enabled").map(json_truthy).unwrap_or(true);
    let next_enabled = enabled.unwrap_or(!current);
    updated.insert("enabled".into(), Value::Bool(next_enabled));
    updated
}

/// Apply superseded lifecycle fields onto the old memory record after publishing its successor.
pub fn apply_supersede_old(
    old: &Map<String, Value>,
    successor_id: &str,
    edit: &Map<String, Value>,
) -> Map<String, Value> {
    let mut updated = old.clone();
    updated.insert("status".into(), Value::String("superseded".into()));
    updated.insert("status_reason".into(), Value::String("stale".into()));
    updated.insert("superseded_by".into(), json!({"item_id": successor_id}));
    updated.insert(
        "provenance".into(),
        Value::Object(edited_provenance(&updated, edit)),
    );
    updated
}

/// Filter memory records (`scope`, `enabled`, `eligible`, or `clear_plan`).
pub fn filter_memory_records(
    memories: &[Map<String, Value>],
    mode: &str,
    scope: Option<&str>,
    include_packages: bool,
) -> Value {
    match mode {
        "scope" => {
            let rows: Vec<Value> = match scope {
                Some("global") | Some("project") => memories
                    .iter()
                    .filter(|m| m.get("scope").and_then(Value::as_str) == scope)
                    .cloned()
                    .map(Value::Object)
                    .collect(),
                _ => memories.iter().cloned().map(Value::Object).collect(),
            };
            Value::Array(rows)
        }
        "enabled" => Value::Array(
            memories
                .iter()
                .filter(|m| m.get("enabled").map(json_truthy).unwrap_or(true))
                .cloned()
                .map(Value::Object)
                .collect(),
        ),
        "eligible" => Value::Array(
            memories
                .iter()
                .filter(|m| {
                    m.get("enabled").map(json_truthy).unwrap_or(true)
                        && is_eligible_memory(m, include_packages)
                })
                .cloned()
                .map(Value::Object)
                .collect(),
        ),
        "clear_plan" => {
            let non_pkg: Vec<&Map<String, Value>> = memories
                .iter()
                .filter(|m| !m.get("is_package").map(json_truthy).unwrap_or(false))
                .collect();
            let total = non_pkg.len();
            let global = non_pkg
                .iter()
                .filter(|m| m.get("scope").and_then(Value::as_str) == Some("global"))
                .count();
            let project = non_pkg
                .iter()
                .filter(|m| m.get("scope").and_then(Value::as_str) == Some("project"))
                .count();
            let ids: Vec<Value> = non_pkg
                .iter()
                .map(|m| Value::String(m.get("id").and_then(Value::as_str).unwrap_or("").into()))
                .collect();
            json!({
                "total": total,
                "global": global,
                "project": project,
                "ids": ids,
            })
        }
        _ => Value::Array(Vec::new()),
    }
}

/// Resolve memory/skills target directory (ensuring global directory exists).
pub fn resolve_storage_dir(
    scope: &str,
    kind: &str,
    server_dir: &str,
    project_path: Option<&str>,
) -> Result<String, String> {
    if scope == "global" {
        fs::create_dir_all(server_dir).map_err(|e| e.to_string())?;
        return Ok(server_dir.to_string());
    }
    let proj = project_path.filter(|p| !p.is_empty()).ok_or_else(|| {
        if kind == "skills" {
            "project_path required for project-scoped skill storage".to_string()
        } else {
            "project_path required for project-scoped memory storage".to_string()
        }
    })?;
    let sub = if kind == "skills" {
        PROJECT_SKILLS_SUBDIR
    } else {
        PROJECT_MEMORY_SUBDIR
    };
    Ok(Path::new(proj).join(sub).to_string_lossy().into_owned())
}

fn copy_regular_nofollow(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let mut reader = fs_util::open_regular_nofollow(src).map_err(|e| e.to_string())?;
    let mut writer = fs_util::create_new_nofollow(dst, Some(0o600)).map_err(|e| e.to_string())?;
    if let Err(err) = std::io::copy(&mut reader, &mut writer) {
        drop(writer);
        let _ = fs::remove_file(dst);
        return Err(err.to_string());
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            continue;
        }
        let dest = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dest)?;
        } else if ty.is_file() {
            copy_regular_nofollow(&entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn move_path(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        copy_dir_recursive(src, dst)?;
        fs::remove_dir_all(src).map_err(|e| e.to_string())?;
    } else {
        copy_regular_nofollow(src, dst)?;
        fs::remove_file(src).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Split-migrate legacy project flat `.md` memories from `.tofu/skills/` to `.tofu/memories/`.
pub fn migrate_project_flat_memories(root: &Path) -> Vec<Map<String, Value>> {
    let mut logs = Vec::new();
    let legacy_dir = root.join(LEGACY_PROJECT_MEMORY_SUBDIR);
    if !legacy_dir.is_dir() {
        return logs;
    }
    let target_dir = root.join(PROJECT_MEMORY_SUBDIR);
    let Ok(read_dir) = fs::read_dir(&legacy_dir) else {
        return logs;
    };
    let mut names: Vec<String> = read_dir
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| !n.starts_with('.') && n.ends_with(".md"))
        .collect();
    names.sort();
    for entry in names {
        let src = legacy_dir.join(&entry);
        if !src.is_file() {
            continue;
        }
        let dst = target_dir.join(&entry);
        if dst.exists() {
            logs.push(
                json!({
                    "level": "warning",
                    "message": format!(
                        "[Memory] split-migration collision: {entry} exists in both {} and {} — keeping both (new location wins)",
                        legacy_dir.display(),
                        target_dir.display()
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
            continue;
        }
        if let Err(e) = fs::create_dir_all(&target_dir)
            .map_err(|err| err.to_string())
            .and_then(|()| move_path(&src, &dst))
        {
            logs.push(
                json!({
                    "level": "warning",
                    "message": format!(
                        "[Memory] split-migration failed for {}: {e} (left in legacy location, still readable)",
                        src.display()
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
        } else {
            logs.push(
                json!({
                    "level": "info",
                    "message": format!(
                        "[Memory] split-migrated project memory {entry} → {}",
                        target_dir.display()
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
        }
    }
    logs
}

/// Split-migrate global skill packages from server global memories dir to skills dir.
pub fn migrate_server_store_packages(mem_dir: &Path, skills_dir: &Path) -> Vec<Map<String, Value>> {
    let mut logs = Vec::new();
    let Ok(read_dir) = fs::read_dir(mem_dir) else {
        return logs;
    };
    let mut packages: Vec<String> = read_dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            if !e.path().is_dir() {
                return None;
            }
            Some(name)
        })
        .collect();
    packages.sort();
    for entry in packages {
        let src = mem_dir.join(&entry);
        if !src.join("SKILL.md").is_file() {
            continue;
        }
        let dst = skills_dir.join(&entry);
        if dst.exists() {
            logs.push(
                json!({
                    "level": "warning",
                    "message": format!(
                        "[Memory] split-migration collision: package {entry} exists in both server stores — keeping both (skills store wins)"
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
            continue;
        }
        if let Err(e) = fs::create_dir_all(skills_dir)
            .map_err(|err| err.to_string())
            .and_then(|()| move_path(&src, &dst))
        {
            logs.push(
                json!({
                    "level": "warning",
                    "message": format!(
                        "[Memory] split-migration failed for package {}: {e} (left in memory store, still readable)",
                        src.display()
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
        } else {
            logs.push(
                json!({
                    "level": "info",
                    "message": format!(
                        "[Memory] split-migrated global skill package {entry} → {}",
                        skills_dir.display()
                    )
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
        }
    }
    logs
}

/// Snapshot file path for one `(data_dir, directory, scope)`.
pub fn persisted_snapshot_path(data_dir: &str, directory: &str, scope: &str) -> PathBuf {
    let stem = snapshot_identity_hex(directory, scope);
    Path::new(data_dir)
        .join("cache")
        .join("memory-listing")
        .join(format!("{stem}.json"))
}

/// Read and validate a persisted resident-listing snapshot directly from disk.
pub fn load_persisted_snapshot_file(
    data_dir: &str,
    directory: &str,
    scope: &str,
) -> Option<(SnapshotEntryList, f64)> {
    let path = persisted_snapshot_path(data_dir, directory, scope);
    let raw = fs_util::read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES).ok()?;
    parse_persisted_snapshot(&raw, directory, scope)
}

/// Atomically persist a resident-listing snapshot to disk (`0o600`, no fsync).
pub fn persist_snapshot_file(
    data_dir: &str,
    directory: &str,
    scope: &str,
    entries: &[(String, Map<String, Value>)],
    walked_at: f64,
) -> Result<(), String> {
    let path = persisted_snapshot_path(data_dir, directory, scope);
    let payload = serialize_persisted_snapshot(directory, scope, entries, walked_at);
    fs_util::atomic_write_text(&path, &payload, Some(0o600), false)
}

fn project_memory_record_owned(
    mut memory: Map<String, Value>,
    record_view: &str,
) -> Map<String, Value> {
    if record_view == "complete" {
        return memory;
    }
    let keep_status = !is_active_lesson(&memory);
    let keep_sensitive = memory.get("sensitive").map(json_truthy).unwrap_or(false);
    let mut record = Map::with_capacity(MEMORY_RETRIEVAL_RECORD_KEYS.len() + 2);
    for &key in MEMORY_RETRIEVAL_RECORD_KEYS {
        if let Some(v) = memory.remove(key) {
            record.insert(key.to_string(), v);
        }
    }
    if keep_status {
        if let Some(v) = memory.remove("status") {
            record.insert("status".into(), v);
        }
    }
    if keep_sensitive {
        record.insert("sensitive".into(), Value::Bool(true));
    }
    record
}

/// Scan-scoped cache for `PATH`, `env_present`, and binary resolution so directory
/// scans do not re-read the process environment or re-stat `PATH` on every card.
struct ScanEnvCache {
    path_env: Option<String>,
    env_present: Option<HashSet<String>>,
    bin_cache: HashMap<String, bool>,
    platform: &'static str,
}

impl ScanEnvCache {
    fn new() -> Self {
        Self {
            path_env: None,
            env_present: None,
            bin_cache: HashMap::new(),
            platform: current_python_platform(),
        }
    }

    fn has_binary(&mut self, binary: &str) -> bool {
        if let Some(&cached) = self.bin_cache.get(binary) {
            return cached;
        }
        let path_env = self
            .path_env
            .get_or_insert_with(|| std::env::var("PATH").unwrap_or_default());
        let found = which_on_path(binary, path_env);
        self.bin_cache.insert(binary.to_owned(), found);
        found
    }

    fn has_env(&mut self, var: &str) -> bool {
        let env_present = self.env_present.get_or_insert_with(|| {
            std::env::vars()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, _)| k)
                .collect()
        });
        env_present.contains(var)
    }

    fn check_eligible(&mut self, mem: &Map<String, Value>) -> (bool, Vec<String>) {
        if record_is_requirement_free(mem) {
            return (true, Vec::new());
        }
        let mut reasons = Vec::new();
        for binary in coerce_str_list(mem.get("requires_bins")) {
            if !self.has_binary(&binary) {
                reasons.push(format!("binary `{binary}` not found on PATH"));
            }
        }
        let any_bins = coerce_str_list(mem.get("requires_any_bins"));
        if !any_bins.is_empty() && !any_bins.iter().any(|b| self.has_binary(b)) {
            reasons.push(format!("none of `{}` found on PATH", any_bins.join("`/`")));
        }
        for var in coerce_str_list(mem.get("requires_env")) {
            if !self.has_env(&var) {
                reasons.push(format!("env var `{var}` not set"));
            }
        }
        let required_os = coerce_str_list(mem.get("requires_os"));
        if !required_os.is_empty() && !required_os.iter().any(|o| o == self.platform) {
            let repr_list: Vec<String> = required_os
                .iter()
                .map(|o| crate::contracts::py_repr_str(o))
                .collect();
            reasons.push(format!(
                "requires OS in [{}]; current={}",
                repr_list.join(", "),
                self.platform
            ));
        }
        (reasons.is_empty(), reasons)
    }
}

/// Append a single line (including trailing `\n` if present) into `out`, stopping at
/// `max_chars` complete UTF-8 code points so an unbounded line never forces a full-file read.
fn append_line_up_to_chars(
    reader: &mut BufReader<File>,
    max_chars: usize,
    out: &mut Vec<u8>,
) -> Option<usize> {
    let mut chars_seen = 0usize;
    loop {
        let available = reader.fill_buf().ok()?;
        if available.is_empty() {
            break;
        }
        let mut consumed = 0usize;
        let mut done = false;
        for &b in available {
            let is_lead = (b & 0xC0) != 0x80;
            if is_lead && chars_seen >= max_chars {
                done = true;
                break;
            }
            if is_lead {
                chars_seen += 1;
            }
            consumed += 1;
            if b == b'\n' {
                done = true;
                break;
            }
        }
        out.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if done {
            break;
        }
    }
    Some(chars_seen)
}

/// Append up to `max_chars` complete UTF-8 code points across newlines into `out`.
fn append_up_to_chars(
    reader: &mut BufReader<File>,
    max_chars: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    if max_chars == 0 {
        return Some(());
    }
    let mut chars_seen = 0usize;
    loop {
        let available = reader.fill_buf().ok()?;
        if available.is_empty() {
            break;
        }
        let mut consumed = 0usize;
        let mut done = false;
        for &b in available {
            let is_lead = (b & 0xC0) != 0x80;
            if is_lead && chars_seen >= max_chars {
                done = true;
                break;
            }
            if is_lead {
                chars_seen += 1;
            }
            consumed += 1;
        }
        out.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if done {
            break;
        }
    }
    Some(())
}

/// Stream only the frontmatter envelope (and optional bounded body prefix) from disk
/// so `!include_body` scans never read markdown bodies.
fn read_bounded_memory_source(
    filepath: &Path,
    include_body: bool,
    body_char_limit: Option<usize>,
) -> Option<String> {
    if include_body && body_char_limit.is_none() {
        return fs_util::read_regular_nofollow_to_string_bounded(filepath, MAX_PAYLOAD_BYTES).ok();
    }
    let file = fs_util::open_regular_nofollow(filepath).ok()?;
    let mut reader = BufReader::new(file);
    let limit = body_char_limit.unwrap_or(0);
    let first_budget = if include_body {
        MEMORY_FRONTMATTER_READ_MAX_CHARS.min(limit.max(4))
    } else {
        MEMORY_FRONTMATTER_READ_MAX_CHARS
    };
    let first_cap = if include_body {
        first_budget.max(limit).saturating_add(1)
    } else {
        first_budget.saturating_add(1)
    };
    let mut buf = Vec::new();
    let first_chars = append_line_up_to_chars(&mut reader, first_cap, &mut buf)?;
    let first_str = std::str::from_utf8(&buf).ok()?;
    let first_no_bom = first_str.strip_prefix('\u{FEFF}').unwrap_or(first_str);
    if first_chars > first_budget {
        if include_body {
            return Some(first_no_bom.chars().take(limit).collect());
        }
        if first_no_bom.starts_with("---") {
            return None;
        }
        return Some(String::new());
    }
    if first_no_bom.trim() != "---" {
        if !include_body {
            return Some(String::new());
        }
        if first_chars >= limit {
            return Some(first_str.chars().take(limit).collect());
        }
        append_up_to_chars(&mut reader, limit - first_chars, &mut buf)?;
        return String::from_utf8(buf).ok();
    }

    let mut retained = first_chars;
    loop {
        let remaining_fm = MEMORY_FRONTMATTER_READ_MAX_CHARS.saturating_sub(retained);
        let line_start = buf.len();
        let count = append_line_up_to_chars(&mut reader, remaining_fm.saturating_add(1), &mut buf)?;
        if buf.len() == line_start {
            return Some(String::new());
        }
        if retained + count > MEMORY_FRONTMATTER_READ_MAX_CHARS {
            return None;
        }
        retained += count;
        let line_str = std::str::from_utf8(&buf[line_start..]).ok()?;
        if line_str.trim() == "---" {
            if include_body && limit > 0 {
                append_up_to_chars(&mut reader, limit, &mut buf)?;
            }
            return String::from_utf8(buf).ok();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_memory_file_native_with_env(
    filepath: &Path,
    scope: &str,
    package_dir: Option<&Path>,
    memory_id_override: Option<&str>,
    include_body: bool,
    body_char_limit: Option<usize>,
    record_view: &str,
    env_cache: &mut ScanEnvCache,
) -> Option<Map<String, Value>> {
    validate_memory_record_view(record_view, include_body).ok()?;
    let text = read_bounded_memory_source(filepath, include_body, body_char_limit)?;
    let (meta, body) = parse_frontmatter(&text);
    let (catalog_id, origin, sidecar_allow_implicit) = package_dir
        .map(|pkg| read_package_sidecars_native(pkg, true))
        .unwrap_or_default();

    let mut mem = assemble_memory_record(
        &meta,
        &body,
        &filepath.to_string_lossy(),
        scope,
        package_dir.map(|p| p.to_str().unwrap_or("")),
        memory_id_override,
        &catalog_id,
        origin.as_ref(),
        sidecar_allow_implicit,
    );
    let (eligible, reasons) = env_cache.check_eligible(&mem);
    mem.insert("eligible".into(), Value::Bool(eligible));
    mem.insert(
        "ineligible_reasons".into(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    Some(project_memory_record_owned(mem, record_view))
}

/// Pure-Rust bounded file read + parse for standalone Rust callers (`tofu-engine` / CLI).
pub fn read_memory_file_native(
    filepath: &Path,
    scope: &str,
    package_dir: Option<&Path>,
    memory_id_override: Option<&str>,
    include_body: bool,
    body_char_limit: Option<usize>,
    record_view: &str,
) -> Option<Map<String, Value>> {
    let mut env_cache = ScanEnvCache::new();
    read_memory_file_native_with_env(
        filepath,
        scope,
        package_dir,
        memory_id_override,
        include_body,
        body_char_limit,
        record_view,
        &mut env_cache,
    )
}

/// Pure-Rust directory scanner for standalone Rust callers (`tofu-engine` / CLI).
pub fn scan_memory_dir_native(
    dirpath: &Path,
    scope: &str,
    include_body: bool,
    record_view: &str,
) -> Vec<Map<String, Value>> {
    if validate_memory_record_view(record_view, include_body).is_err() {
        return Vec::new();
    }
    let Ok(read_dir) = fs::read_dir(dirpath) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf, fs::FileType)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            let file_type = e.file_type().ok()?;
            Some((name, e.path(), file_type))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut env_cache = ScanEnvCache::new();
    let mut flat_records = Vec::new();
    let mut pkg_candidates = Vec::new();
    for (name, path, file_type) in entries {
        if name.ends_with(".md") && file_type.is_file() {
            if let Some(rec) = read_memory_file_native_with_env(
                &path,
                scope,
                None,
                None,
                include_body,
                None,
                record_view,
                &mut env_cache,
            ) {
                flat_records.push(rec);
            }
        } else if file_type.is_dir() {
            pkg_candidates.push((name, path));
        }
    }
    for (name, path) in pkg_candidates {
        if scope == "project" && name == "global" {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if fs::symlink_metadata(&skill_md)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            if let Some(rec) = read_memory_file_native_with_env(
                &skill_md,
                scope,
                Some(&path),
                Some(&name),
                include_body,
                None,
                record_view,
                &mut env_cache,
            ) {
                flat_records.push(rec);
            }
        }
    }
    flat_records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_bounded_unicode_memory_ids() {
        assert_eq!(make_memory_id("Hello, World!"), "hello_world");
        let long_cjk = "记".repeat(160);
        let id = make_memory_id(&long_cjk);
        assert!(id.len() <= MEMORY_GENERATED_ID_MAX_BYTES);
        assert!(id.chars().all(|c| c == '记'));
    }

    #[test]
    fn snapshot_roundtrip_and_precedence_merge() {
        let mut r1 = Map::new();
        r1.insert("id".into(), json!("a"));
        r1.insert("name".into(), json!("A"));
        r1.insert("description".into(), json!("desc"));
        r1.insert("trigger".into(), json!(""));
        r1.insert("enabled".into(), json!(true));
        r1.insert("tags".into(), json!([]));
        r1.insert("scope".into(), json!("global"));
        r1.insert("filepath".into(), json!("/tmp/dir/a.md"));
        r1.insert("is_package".into(), json!(false));
        r1.insert("package_dir".into(), json!(""));
        r1.insert("eligible".into(), json!(true));

        let serialized =
            serialize_persisted_snapshot("/tmp/dir", "global", &[("a.md".into(), r1.clone())], 1.5);
        let (parsed, ts) = parse_persisted_snapshot(&serialized, "/tmp/dir", "global").unwrap();
        assert_eq!(ts, 1.5);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1["id"], json!("a"));

        // Precedence: first ID wins even when the winning record is disabled or a package!
        let mut r1_shadowed = r1.clone();
        r1_shadowed.insert("scope".into(), json!("project"));
        let merged = merge_listing_snapshots(&[vec![r1.clone()], vec![r1_shadowed.clone()]]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["scope"], json!("global"));

        let mut r1_disabled = r1;
        r1_disabled.insert("enabled".into(), json!(false));
        let shadowed_by_disabled = merge_listing_snapshots(&[vec![r1_disabled], vec![r1_shadowed]]);
        assert!(
            shadowed_by_disabled.is_empty(),
            "higher-precedence disabled record must shadow lower-precedence enabled record"
        );
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("tofu-storage-{label}-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if self.0.exists() {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
    }

    #[test]
    fn crud_preparation_supersede_toggle_verify_and_secret_refusal() {
        // Auto-derived description from markdown body when description is empty.
        let (rec, short_warn, auto_desc) = prepare_memory_create(
            &json!("Cargo Offline Rule"),
            &json!(""),
            &json!("# Always pass --locked --offline to cargo commands\nDetails here."),
            &json!(["rust"]),
            &json!("project"),
            Some(&json!({"source_class": "owner_stated", "conversation_id": "c-1"})),
            &json!("  cargo test  "),
        )
        .unwrap();
        assert!(!short_warn);
        assert!(auto_desc);
        assert_eq!(rec["id"], "cargo_offline_rule");
        assert_eq!(
            rec["description"],
            "Always pass --locked --offline to cargo commands"
        );
        assert_eq!(rec["trigger"], "cargo test");

        // Short explicit description raises warning without auto-deriving.
        let (_, warn, auto) = prepare_memory_create(
            &json!("Short"),
            &json!("Too short"),
            &json!("Body line that is long enough to derive"),
            &json!([]),
            &json!("global"),
            None,
            &json!(""),
        )
        .unwrap();
        assert!(warn);
        assert!(!auto);

        // Secret in body or tags is refused with BadRequest on the offending field.
        let secret_err = prepare_memory_create(
            &json!("Leak"),
            &json!("Long enough description for memory item"),
            &json!("Use api_key: sk-proj-1234567890abcdef1234567890abcdef"),
            &json!([]),
            &json!("global"),
            None,
            &json!(""),
        )
        .unwrap_err();
        assert!(matches!(
            secret_err,
            CrudPrepError::BadRequest(ref e) if e.field.as_deref() == Some("body")
        ));

        // Unknown provenance source_class or non-scalar values are rejected.
        let bad_prov = write_provenance(Some(&json!({"source_class": "spoofed"}))).unwrap_err();
        assert_eq!(bad_prov, "Unknown memory source class: 'spoofed'");
        let nested_prov = write_provenance(Some(&json!({
            "source_class": "owner_stated",
            "nested": [1, 2]
        })))
        .unwrap_err();
        assert_eq!(nested_prov, "Memory provenance values must be scalars");

        // Apply update replaces previous edited_* provenance while keeping original provenance.
        let (_, updates, edit) = prepare_update_inputs(
            &json!("cargo_offline_rule"),
            &json!({"body": "Updated body text", "unknown_field": "ignored"}),
            Some(&json!({"source_class": "agent_report", "turn_id": "t-2"})),
        )
        .unwrap();
        let updated = apply_memory_update(&rec, &updates, &edit);
        assert_eq!(updated["body"], "Updated body text");
        assert!(updated.get("unknown_field").is_none());
        assert_eq!(updated["provenance"]["source_class"], "owner_stated");
        assert_eq!(updated["provenance"]["edited_source_class"], "agent_report");
        assert_eq!(updated["provenance"]["edited_turn_id"], "t-2");

        // Supersede validates content-only updates, requires provenance, rejects unchanged unless recurrence=true.
        let non_content_err = validate_supersede_inputs(
            &json!("cargo_offline_rule"),
            &json!({"enabled": false}),
            Some(&json!({"source_class": "owner_stated"})),
        )
        .unwrap_err();
        assert!(matches!(
            non_content_err,
            CrudPrepError::BadRequest(ref e) if e.message.contains("not enabled")
        ));
        let no_prov_err =
            validate_supersede_inputs(&json!("cargo_offline_rule"), &json!({"body": "new"}), None)
                .unwrap_err();
        assert!(matches!(
            no_prov_err,
            CrudPrepError::Value(ref m) if m.contains("write path provenance")
        ));

        let edit_prov = write_provenance(Some(&json!({
            "source_class": "owner_stated",
            "conversation_id": "c-2",
            "turn_id": "t-9",
            "at": "2026-12-01T00:00:00Z"
        })))
        .unwrap();
        let unchanged_err =
            build_supersede_successor(&rec, "cargo_offline_rule", &Map::new(), &edit_prov, false)
                .unwrap_err();
        assert!(unchanged_err.message.contains("Nothing to correct"));

        // Recurrence with unchanged content succeeds and records conversation_id/turn_id recurrence.
        let succ =
            build_supersede_successor(&rec, "cargo_offline_rule", &Map::new(), &edit_prov, true)
                .unwrap();
        assert_eq!(succ["provenance"]["supersedes"], "cargo_offline_rule");
        assert_eq!(succ["recurrences"]["c-2/t-9"], "2026-12-01T00:00:00Z");

        let superseded_old = apply_supersede_old(&rec, "cargo_offline_rule_2", &edit_prov);
        assert_eq!(superseded_old["status"], "superseded");
        assert_eq!(
            superseded_old["superseded_by"]["item_id"],
            "cargo_offline_rule_2"
        );

        // Attempting to supersede an already superseded lesson fails with pointer to successor.
        let already_sup = build_supersede_successor(
            &superseded_old,
            "cargo_offline_rule",
            &json!({"body": "v3"}).as_object().unwrap().clone(),
            &edit_prov,
            false,
        )
        .unwrap_err();
        assert!(already_sup
            .message
            .contains("its current version is 'cargo_offline_rule_2'"));

        // Toggle, verify, and package mutation guard.
        let toggled = apply_toggle_mutation(&rec, None);
        assert_eq!(toggled["enabled"], false);
        assert_eq!(apply_toggle_mutation(&toggled, Some(true))["enabled"], true);

        let (_, stamp) = prepare_verify_inputs(
            &json!("cargo_offline_rule"),
            &json!({"by": "accepted_result"}),
        )
        .unwrap();
        let verified = apply_verify_mutation(&rec, &stamp).unwrap();
        assert_eq!(verified["provenance"]["verified_by"], "accepted_result");
        assert_eq!(apply_verify_mutation(&superseded_old, &stamp), None);

        let mut pkg = rec.clone();
        pkg.insert("is_package".into(), json!(true));
        assert_eq!(apply_verify_mutation(&pkg, &stamp), None);
        let pkg_err = guard_not_package(Some(&pkg), "skill_a", "delete").unwrap_err();
        assert!(pkg_err.message.contains("installed skill package"));
    }

    #[test]
    fn snapshot_corruption_rejection_disk_roundtrip_and_collision_ids() {
        let tmp = TempDirGuard::new("snapshot");
        let dir = tmp.0.join("mem");
        let dir_str = dir.to_string_lossy().into_owned();
        let mut rec = Map::new();
        rec.insert("id".into(), json!("m1"));
        rec.insert("name".into(), json!("M1"));
        rec.insert("description".into(), json!("desc"));
        rec.insert("trigger".into(), json!(""));
        rec.insert("enabled".into(), json!(true));
        rec.insert("tags".into(), json!(["t1"]));
        rec.insert("scope".into(), json!("global"));
        rec.insert(
            "filepath".into(),
            json!(dir.join("m1.md").to_string_lossy()),
        );
        rec.insert("is_package".into(), json!(false));
        rec.insert("package_dir".into(), json!(""));
        rec.insert("eligible".into(), json!(true));

        persist_snapshot_file(
            &tmp.0.to_string_lossy(),
            &dir_str,
            "global",
            &[("m1.md".into(), rec.clone())],
            42.5,
        )
        .unwrap();
        let (loaded, walked_at) =
            load_persisted_snapshot_file(&tmp.0.to_string_lossy(), &dir_str, "global").unwrap();
        assert_eq!(walked_at, 42.5);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].1["id"], "m1");

        // Corrupt / poisoned snapshots must all return None.
        let valid_json =
            serialize_persisted_snapshot(&dir_str, "global", &[("m1.md".into(), rec.clone())], 1.0);
        assert!(parse_persisted_snapshot("{bad", &dir_str, "global").is_none());
        assert!(parse_persisted_snapshot(&valid_json, &dir_str, "project").is_none());
        assert!(parse_persisted_snapshot(&valid_json, "/other/dir", "global").is_none());

        let mut wrong_schema: Value = serde_json::from_str(&valid_json).unwrap();
        wrong_schema["schema"] = json!(999);
        assert!(parse_persisted_snapshot(&wrong_schema.to_string(), &dir_str, "global").is_none());

        // Hidden filename entry rejected.
        let hidden = serialize_persisted_snapshot(
            &dir_str,
            "global",
            &[(".hidden.md".into(), rec.clone())],
            1.0,
        );
        assert!(parse_persisted_snapshot(&hidden, &dir_str, "global").is_none());

        // Path-poisoned entry pointing outside `directory/name` rejected!
        let mut poisoned = rec;
        poisoned.insert("filepath".into(), json!("/etc/passwd"));
        let poisoned_json =
            serialize_persisted_snapshot(&dir_str, "global", &[("m1.md".into(), poisoned)], 1.0);
        assert!(parse_persisted_snapshot(&poisoned_json, &dir_str, "global").is_none());

        // Collision ID resolution avoids both bare and `.md` names.
        let occupied = HashSet::from(["note_1.md".to_owned(), "note_2".to_owned()]);
        assert_eq!(choose_free_memory_id("note", &occupied), "note_3");
    }

    #[test]
    fn eligibility_gates_projection_markdown_roundtrip_and_dir_scanning() {
        let tmp = TempDirGuard::new("scan");
        let bin_dir = tmp.0.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_bin = bin_dir.join("mytool");
        fs::write(&fake_bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        fs_util::set_mode(&fake_bin, 0o755).unwrap();

        let env_set = HashSet::from(["MY_KEY".to_owned()]);
        let path_str = bin_dir.to_string_lossy();

        // Satisfied requirements -> eligible.
        let ok_mem = json!({
            "requires_bins": ["mytool"],
            "requires_any_bins": ["missing_bin", "mytool"],
            "requires_env": ["MY_KEY"],
            "requires_os": ["linux"],
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            check_memory_eligible(&ok_mem, &path_str, &env_set, "linux"),
            (true, Vec::new())
        );

        // Missing binary, missing env, and wrong OS each report exact reasons.
        let bad_mem = json!({
            "requires_bins": ["absent_bin"],
            "requires_any_bins": ["a", "b"],
            "requires_env": ["MISSING_ENV"],
            "requires_os": ["darwin"],
        })
        .as_object()
        .unwrap()
        .clone();
        let (elig, reasons) = check_memory_eligible(&bad_mem, &path_str, &env_set, "linux");
        assert!(!elig);
        assert_eq!(reasons.len(), 4);
        assert!(reasons[0].contains("absent_bin"));
        assert!(reasons[1].contains("`a`/`b`"));
        assert!(reasons[2].contains("MISSING_ENV"));
        assert!(reasons[3].contains("current=linux"));

        // `always: true` overrides all gates.
        let mut always_mem = bad_mem;
        always_mem.insert("always".into(), json!(true));
        assert_eq!(
            check_memory_eligible(&always_mem, &path_str, &env_set, "linux"),
            (true, Vec::new())
        );

        // Record view validation & retrieval projection.
        assert_eq!(
            validate_memory_record_view("retrieval", true),
            Err("record_view='retrieval' requires include_body=False".to_owned())
        );
        assert_eq!(
            validate_memory_record_view("bogus", false),
            Err("record_view must be 'complete' or 'retrieval'".to_owned())
        );

        // Markdown roundtrip + native directory scan with flat memory and skill package.
        let scan_dir = tmp.0.join("project_mem");
        fs::create_dir_all(&scan_dir).unwrap();
        let mut lesson = new_memory_record(
            "Rust Build",
            "Use locked offline cargo invocations",
            "Always run cargo test --locked --offline.",
            &["rust".into()],
            "project",
            write_provenance(Some(&json!({"source_class": "owner_stated"}))).unwrap(),
            Map::new(),
            "cargo",
        );
        lesson.insert("sensitive".into(), json!(true));
        let (md_text, _) = serialize_memory_markdown(&lesson, Some("2026-12-01T00:00:00Z"));
        fs::write(scan_dir.join("rust_build.md"), &md_text).unwrap();
        // Hidden file and `global/` subdir inside project scope must be skipped.
        fs::write(scan_dir.join(".ignored.md"), &md_text).unwrap();
        let skipped_global = scan_dir.join("global");
        fs::create_dir_all(&skipped_global).unwrap();
        fs::write(
            skipped_global.join("SKILL.md"),
            "---\nname: Global\n---\nignored",
        )
        .unwrap();

        // Skill package with sidecars.
        let pkg_dir = scan_dir.join("my_skill");
        fs::create_dir_all(pkg_dir.join("agents")).unwrap();
        fs::write(
            pkg_dir.join("SKILL.md"),
            "---\nname: My Skill\ndescription: Skill desc\n---\nSkill instructions.",
        )
        .unwrap();
        fs::write(pkg_dir.join(".catalog_id"), "cat-99\n").unwrap();
        fs::write(
            pkg_dir.join(".skill-origin.json"),
            r#"{"source_registry":"official","source_revision":"rev-7"}"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("agents/openai.yaml"),
            "policy:\n  allow_implicit_invocation: false\n",
        )
        .unwrap();

        let scanned = scan_memory_dir_native(&scan_dir, "project", true, "complete");
        assert_eq!(scanned.len(), 2);
        let flat = scanned.iter().find(|r| r["id"] == "rust_build").unwrap();
        assert_eq!(flat["sensitive"], true);
        assert_eq!(flat["provenance"]["source_class"], "owner_stated");
        let retrieval = project_memory_record(flat, "retrieval");
        assert_eq!(retrieval["sensitive"], true);
        assert!(retrieval.get("body").is_none());

        let pkg = scanned.iter().find(|r| r["id"] == "my_skill").unwrap();
        assert_eq!(pkg["is_package"], true);
        assert_eq!(pkg["catalog_id"], "cat-99");
        assert_eq!(pkg["source_registry"], "official");
        assert_eq!(pkg["allow_implicit_invocation"], false);

        // Bounded body reading respects body_char_limit.
        let truncated = read_memory_file_native(
            &scan_dir.join("rust_build.md"),
            "project",
            None,
            None,
            true,
            Some(10),
            "complete",
        )
        .unwrap();
        assert_eq!(truncated["body"], "Always ru");
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_scan_memory_dir_retrieval() {
        use std::time::Instant;

        let tmp = TempDirGuard::new("bench-scan-500");
        let dir = tmp.0.join("memories");
        fs::create_dir_all(&dir).unwrap();
        let body_padding = "This is detailed procedural guidance for engineering workflows and verification steps.\n".repeat(95);
        for i in 0..500usize {
            let extra = if i % 10 == 0 {
                "requires_bins:\n  - sh\nrequires_env:\n  - PATH\n"
            } else {
                ""
            };
            let content = format!(
                "---\nname: Memory Card {i}\ndescription: Retrieval description for card number {i} covering domain {d}\nenabled: true\ntags:\n  - rust\n  - perf\n{extra}---\n\n# Card {i}\n{body_padding}",
                d = i % 17,
            );
            fs::write(dir.join(format!("card_{i:04}.md")), content).unwrap();
        }

        // Warm once to avoid cold page-cache skew.
        let warm = scan_memory_dir_native(&dir, "project", false, "retrieval");
        assert_eq!(warm.len(), 500);

        let iters = 10usize;
        let start = Instant::now();
        let mut total_eligible = 0usize;
        for _ in 0..iters {
            let records = scan_memory_dir_native(&dir, "project", false, "retrieval");
            assert_eq!(records.len(), 500);
            total_eligible += records
                .iter()
                .filter(|r| r.get("eligible") == Some(&Value::Bool(true)))
                .count();
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        eprintln!(
            "[BENCH] tofu-memory::scan_memory_dir_native (500 x ~8KB md, include_body=false, retrieval): {:.2} ms/scan (eligible_total={})",
            elapsed_ms, total_eligible
        );
    }

    #[test]
    fn split_migration_moves_legacy_items_handles_collisions_and_is_idempotent() {
        let tmp = TempDirGuard::new("migrate");
        let legacy_dir = tmp.0.join(LEGACY_PROJECT_MEMORY_SUBDIR);
        let target_dir = tmp.0.join(PROJECT_MEMORY_SUBDIR);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        fs::write(legacy_dir.join("move_me.md"), "# Move me").unwrap();
        fs::write(legacy_dir.join("collide.md"), "# Legacy version").unwrap();
        fs::write(target_dir.join("collide.md"), "# New version").unwrap();

        let logs = migrate_project_flat_memories(&tmp.0);
        assert_eq!(logs.len(), 2);
        assert!(
            logs.iter()
                .any(|l| l["level"] == "info"
                    && l["message"].as_str().unwrap().contains("move_me.md"))
        );
        assert!(logs
            .iter()
            .any(|l| l["level"] == "warning"
                && l["message"].as_str().unwrap().contains("collide.md")));

        assert!(!legacy_dir.join("move_me.md").exists());
        assert_eq!(
            fs::read_to_string(target_dir.join("move_me.md")).unwrap(),
            "# Move me"
        );
        // Collision leaves new version untouched and keeps legacy file.
        assert_eq!(
            fs::read_to_string(target_dir.join("collide.md")).unwrap(),
            "# New version"
        );
        assert!(legacy_dir.join("collide.md").exists());

        // Server package migration moves SKILL.md dirs and preserves collisions.
        let srv_mem = tmp.0.join("srv_mem");
        let srv_skills = tmp.0.join("srv_skills");
        fs::create_dir_all(srv_mem.join("pkg_move")).unwrap();
        fs::write(srv_mem.join("pkg_move/SKILL.md"), "# Skill").unwrap();
        fs::create_dir_all(srv_mem.join("pkg_collide")).unwrap();
        fs::write(srv_mem.join("pkg_collide/SKILL.md"), "# Old").unwrap();
        fs::create_dir_all(srv_skills.join("pkg_collide")).unwrap();
        fs::write(srv_skills.join("pkg_collide/SKILL.md"), "# New").unwrap();

        let pkg_logs = migrate_server_store_packages(&srv_mem, &srv_skills);
        assert_eq!(pkg_logs.len(), 2);
        assert!(!srv_mem.join("pkg_move").exists());
        assert!(srv_skills.join("pkg_move/SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(srv_skills.join("pkg_collide/SKILL.md")).unwrap(),
            "# New"
        );

        // Precedence store dirs ordering & resolve_storage_dir error check.
        let dirs = iter_memory_store_dirs(
            "/srv/skills",
            "/srv/mem",
            Some("/proj"),
            &["/proj".into(), "/extra".into()],
        );
        assert_eq!(dirs[0], ("/srv/skills".into(), "global".into()));
        assert_eq!(dirs[1], ("/srv/mem".into(), "global".into()));
        assert_eq!(dirs.len(), 2 + 2 * 3);
        assert_eq!(
            resolve_storage_dir("project", "memories", "/srv/mem", None),
            Err("project_path required for project-scoped memory storage".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn sidecars_reject_symlink_fifo_and_oversized() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("sidecars-nofollow");
        let outside = tmp.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let ext_cat = outside.join("cat");
        fs::write(&ext_cat, "leaked-cat\n").unwrap();
        let ext_origin = outside.join("origin.json");
        fs::write(&ext_origin, r#"{"source_registry":"evil"}"#).unwrap();
        let ext_yaml = outside.join("openai.yaml");
        fs::write(&ext_yaml, "policy:\n  allow_implicit_invocation: false\n").unwrap();

        // Symlinked sidecars must all be ignored.
        let pkg_sym = tmp.0.join("pkg-sym");
        fs::create_dir_all(pkg_sym.join("agents")).unwrap();
        symlink(&ext_cat, pkg_sym.join(".catalog_id")).unwrap();
        symlink(&ext_origin, pkg_sym.join(".skill-origin.json")).unwrap();
        symlink(&ext_yaml, pkg_sym.join("agents/openai.yaml")).unwrap();
        assert_eq!(
            read_package_sidecars_native(&pkg_sym, true),
            (String::new(), None, None)
        );

        // Native memory reader must match (deduplicated through read_package_sidecars_native).
        fs::write(
            pkg_sym.join("SKILL.md"),
            "---\nname: Sym Skill\ndescription: desc\n---\nbody\n",
        )
        .unwrap();
        let rec = read_memory_file_native(
            &pkg_sym.join("SKILL.md"),
            "project",
            Some(&pkg_sym),
            Some("pkg-sym"),
            true,
            None,
            "complete",
        )
        .unwrap();
        assert_eq!(rec["catalog_id"], "");
        assert_eq!(rec["source_registry"], "");
        assert_eq!(rec["allow_implicit_invocation"], true);

        // FIFO sidecars must be rejected without blocking.
        let pkg_fifo = tmp.0.join("pkg-fifo");
        fs::create_dir_all(pkg_fifo.join("agents")).unwrap();
        fs_util::make_fifo(&pkg_fifo.join(".catalog_id"));
        fs_util::make_fifo(&pkg_fifo.join(".skill-origin.json"));
        fs_util::make_fifo(&pkg_fifo.join("agents/openai.yaml"));
        let pkg_fifo_clone = pkg_fifo.clone();
        let fifo_res = fs_util::run_nonblocking("read_package_sidecars_native(fifo)", move || {
            read_package_sidecars_native(&pkg_fifo_clone, true)
        });
        assert_eq!(fifo_res, (String::new(), None, None));

        // Oversized sidecars must be rejected (including 4_097-byte whitespace-padded .catalog_id).
        let pkg_big = tmp.0.join("pkg-big");
        fs::create_dir_all(pkg_big.join("agents")).unwrap();
        fs::write(
            pkg_big.join(".catalog_id"),
            format!("{}ok", " ".repeat(4_095)),
        )
        .unwrap();
        let big_origin = format!(r#"{{"k":"{}"}}"#, "a".repeat(4_096));
        fs::write(pkg_big.join(".skill-origin.json"), big_origin).unwrap();
        let big_yaml = format!(
            "policy:\n  allow_implicit_invocation: false\n# {}\n",
            "x".repeat(4_096)
        );
        fs::write(pkg_big.join("agents/openai.yaml"), big_yaml).unwrap();
        assert_eq!(
            read_package_sidecars_native(&pkg_big, true),
            (String::new(), None, None)
        );

        // Multi-byte UTF-8 `.skill-origin.json` at exactly 4_096 chars (> 4_096 bytes) stays accepted.
        let pkg_mb = tmp.0.join("pkg-mb");
        fs::create_dir_all(&pkg_mb).unwrap();
        let mb_val = "🚀".repeat(4_096 - 8);
        let mb_origin = format!(r#"{{"k":"{mb_val}"}}"#);
        assert_eq!(mb_origin.chars().count(), 4_096);
        assert!(mb_origin.len() > 4_096);
        fs::write(pkg_mb.join(".skill-origin.json"), mb_origin).unwrap();
        let (_, mb_parsed, _) = read_package_sidecars_native(&pkg_mb, false);
        assert_eq!(mb_parsed.unwrap()["k"], mb_val);
    }

    #[cfg(unix)]
    #[test]
    fn load_persisted_snapshot_file_rejects_symlink_and_fifo() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("snap-nofollow");
        let data_dir = tmp.0.join("data");
        let mem_dir = tmp.0.join("mem");
        let data_str = data_dir.to_string_lossy().into_owned();
        let mem_str = mem_dir.to_string_lossy().into_owned();
        persist_snapshot_file(&data_str, &mem_str, "global", &[], 12.0).unwrap();
        let snap_path = persisted_snapshot_path(&data_str, &mem_str, "global");

        let real_copy = tmp.0.join("real_snapshot.json");
        fs::rename(&snap_path, &real_copy).unwrap();
        symlink(&real_copy, &snap_path).unwrap();
        assert!(load_persisted_snapshot_file(&data_str, &mem_str, "global").is_none());

        fs::remove_file(&snap_path).unwrap();
        fs_util::make_fifo(&snap_path);
        let d = data_str.clone();
        let m = mem_str.clone();
        let res = fs_util::run_nonblocking("load_persisted_snapshot_file(fifo)", move || {
            load_persisted_snapshot_file(&d, &m, "global")
        });
        assert!(res.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn read_bounded_memory_source_and_copy_dir_skip_symlink_and_fifo() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("src-copy-nofollow");
        let secret = tmp.0.join("secret.md");
        fs::write(&secret, "---\nname: Secret\n---\nbody\n").unwrap();
        let link = tmp.0.join("link.md");
        symlink(&secret, &link).unwrap();
        assert!(read_bounded_memory_source(&link, true, None).is_none());
        assert!(read_bounded_memory_source(&link, false, None).is_none());

        let fifo = tmp.0.join("pipe.md");
        fs_util::make_fifo(&fifo);
        let f1 = fifo.clone();
        assert!(
            fs_util::run_nonblocking("read_bounded_memory_source(full, fifo)", move || {
                read_bounded_memory_source(&f1, true, None)
            })
            .is_none()
        );
        let f2 = fifo.clone();
        assert!(
            fs_util::run_nonblocking("read_bounded_memory_source(head, fifo)", move || {
                read_bounded_memory_source(&f2, false, None)
            })
            .is_none()
        );

        // copy_dir_recursive must copy regular files and skip symlinks without following them.
        let src = tmp.0.join("src_pkg");
        let dst = tmp.0.join("dst_pkg");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# Skill").unwrap();
        symlink(&secret, src.join("escape.md")).unwrap();
        fs_util::make_fifo(&src.join("pipe"));
        let src_c = src.clone();
        let dst_c = dst.clone();
        fs_util::run_nonblocking("copy_dir_recursive", move || {
            copy_dir_recursive(&src_c, &dst_c)
        })
        .unwrap();
        assert_eq!(fs::read_to_string(dst.join("SKILL.md")).unwrap(), "# Skill");
        assert!(fs::symlink_metadata(dst.join("escape.md")).is_err());
        assert!(fs::symlink_metadata(dst.join("pipe")).is_err());

        // copy_regular_nofollow rejects a pre-existing symlink destination without modifying target.
        let victim = tmp.0.join("victim.md");
        fs::write(&victim, "untouched").unwrap();
        let dst_link = tmp.0.join("dst_link.md");
        symlink(&victim, &dst_link).unwrap();
        assert!(copy_regular_nofollow(&src.join("SKILL.md"), &dst_link).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(fs::symlink_metadata(&dst_link)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
