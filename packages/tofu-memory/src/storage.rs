//! Pure-Rust storage domain logic, record assembly, eligibility, CRUD transforms,
//! snapshot serialization/merging, and direct filesystem memory scanning.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::Utc;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::contracts::{
    normalize_memory_payload, normalize_memory_tags, normalize_memory_trigger,
    normalize_memory_updates, normalize_merge_memory_ids, truncate_utf8, validate_memory_id,
    ContractError, MEMORY_BODY_MAX_CHARS, MEMORY_FRONTMATTER_READ_MAX_CHARS,
    MEMORY_GENERATED_ID_MAX_BYTES, MEMORY_SOURCE_CLASSES,
};
use crate::frontmatter::{
    build_frontmatter, coerce_str_list, extract_package_metadata, parse_frontmatter,
    parse_openai_yaml_policy, value_to_py_str,
};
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

#[allow(clippy::too_many_arguments)]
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
#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex[..32].to_string()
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
    validate_memory_record_view(record_view, include_body).ok()?;
    let raw = fs::read_to_string(filepath).ok()?;
    let text = if include_body && body_char_limit.is_none() {
        raw
    } else {
        slice_bounded_memory_source(&raw, include_body, body_char_limit)?
    };
    let (meta, body) = parse_frontmatter(&text);
    let mut catalog_id = String::new();
    let mut origin: Option<Map<String, Value>> = None;
    let mut sidecar_allow_implicit = None;
    if let Some(pkg) = package_dir {
        let marker = pkg.join(".catalog_id");
        if marker.is_file() {
            if let Ok(s) = fs::read_to_string(&marker) {
                let trimmed = s.trim();
                if trimmed.chars().count() <= 128 {
                    catalog_id = trimmed.to_string();
                }
            }
        }
        let origin_path = pkg.join(".skill-origin.json");
        if origin_path.is_file()
            && !fs::symlink_metadata(&origin_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
        {
            if let Ok(s) = fs::read_to_string(&origin_path) {
                if s.chars().count() <= 4_096 {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&s) {
                        origin = Some(map);
                    }
                }
            }
        }
        let openai_yaml = pkg.join("agents").join("openai.yaml");
        if openai_yaml.is_file()
            && !fs::symlink_metadata(&openai_yaml)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
        {
            if let Ok(s) = fs::read_to_string(&openai_yaml) {
                if s.len() <= 4_096 {
                    sidecar_allow_implicit = parse_openai_yaml_policy(&s);
                }
            }
        }
    }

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
    let path_env = std::env::var("PATH").unwrap_or_default();
    let env_present: HashSet<String> = std::env::vars()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, _)| k)
        .collect();
    let (eligible, reasons) =
        check_memory_eligible(&mem, &path_env, &env_present, current_python_platform());
    mem.insert("eligible".into(), Value::Bool(eligible));
    mem.insert(
        "ineligible_reasons".into(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    Some(project_memory_record(&mem, record_view))
}

fn slice_bounded_memory_source(
    raw: &str,
    include_body: bool,
    body_char_limit: Option<usize>,
) -> Option<String> {
    let limit = body_char_limit.unwrap_or(0);
    let mut lines = raw.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    let first_budget = if include_body {
        MEMORY_FRONTMATTER_READ_MAX_CHARS.min(limit.max(4))
    } else {
        MEMORY_FRONTMATTER_READ_MAX_CHARS
    };
    if first.chars().count() > first_budget {
        if include_body {
            return Some(first.chars().take(limit).collect());
        }
        if first.starts_with("---") {
            return None;
        }
        return Some(String::new());
    }
    if first.trim() != "---" {
        if !include_body {
            return Some(String::new());
        }
        return Some(raw.chars().take(limit).collect());
    }
    let mut retained = first.chars().count();
    let mut byte_end = first.len();
    for line in lines {
        let count = line.chars().count();
        if retained + count > MEMORY_FRONTMATTER_READ_MAX_CHARS {
            return None;
        }
        retained += count;
        byte_end += line.len();
        if line.trim() == "---" {
            let env = &raw[..byte_end];
            if !include_body {
                return Some(env.to_string());
            }
            let body_prefix: String = raw[byte_end..].chars().take(limit).collect();
            return Some(format!("{env}{body_prefix}"));
        }
    }
    Some(String::new())
}

/// Pure-Rust directory scanner for standalone Rust callers (`tofu-engine` / CLI).
pub fn scan_memory_dir_native(
    dirpath: &Path,
    scope: &str,
    include_body: bool,
    record_view: &str,
) -> Vec<Map<String, Value>> {
    let Ok(read_dir) = fs::read_dir(dirpath) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut flat_records = Vec::new();
    let mut pkg_candidates = Vec::new();
    for (name, path) in entries {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if name.ends_with(".md") && meta.file_type().is_file() {
            if let Some(rec) =
                read_memory_file_native(&path, scope, None, None, include_body, None, record_view)
            {
                flat_records.push(rec);
            }
        } else {
            pkg_candidates.push((name, path, meta));
        }
    }
    for (name, path, meta) in pkg_candidates {
        if !meta.file_type().is_dir() {
            continue;
        }
        if scope == "project" && name == "global" {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if fs::symlink_metadata(&skill_md)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            if let Some(rec) = read_memory_file_native(
                &skill_md,
                scope,
                Some(&path),
                Some(&name),
                include_body,
                None,
                record_view,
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

        let mut r1_shadowed = r1.clone();
        r1_shadowed.insert("scope".into(), json!("project"));
        let merged = merge_listing_snapshots(&[vec![r1], vec![r1_shadowed]]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["scope"], json!("global"));
    }
}
