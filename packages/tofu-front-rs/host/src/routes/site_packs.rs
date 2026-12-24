//! Native Rust handlers for three-layer site-pack management
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-browser/src`):
//! - `GET` / `HEAD` `/api/v4/site-packs`
//! - `DELETE` `/api/v4/site-packs/{pack_id}`
//!
//! Layers are resolved in exact precedence order:
//! `lib/site_packs/data/` (core) < `bundles/*/site_packs/` (bundle) <
//! `<data_dir>/config/site_packs/` (user).
//! Also exports `pack_auth_catalog_async()` for `routes/auth_sources.rs`.

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_not_found, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const MAX_PACKS: usize = 64;
const MAX_PACK_FILE_BYTES: u64 = 262_144;
const MAX_INLINE_SCHEMA_CHARS: usize = 8192;

#[derive(Clone, Debug)]
pub(crate) struct LoadedSitePack {
    pub id: String,
    pub name: String,
    pub version: i64,
    pub domains: Vec<String>,
    pub aliases: Vec<String>,
    pub routing_hint: String,
    pub layer: &'static str,
    pub auth_projected: bool,
    pub auth: Option<Value>,
    pub operations: Vec<Value>,
    pub raw_operations: Vec<Value>,
}

impl LoadedSitePack {
    pub fn to_row(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "version": self.version,
            "domains": self.domains,
            "aliases": self.aliases,
            "routing_hint": self.routing_hint,
            "layer": self.layer,
            "writable": self.layer == "user",
            "auth_projected": self.auth_projected,
            "operations": self.operations,
        })
    }
}

fn is_valid_pack_id(pack_id: &str) -> bool {
    let bytes = pack_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub(crate) fn repo_root_from(data: &Path, cwd: &Path) -> PathBuf {
    // Derive checkout root from `<data_dir>/..` when `lib/site_packs/data` exists
    // there, otherwise fall back to `project_root()`.
    if let Some(parent) = data.parent() {
        if parent.join("lib").join("site_packs").join("data").is_dir() {
            return parent.to_path_buf();
        }
    }
    if cwd.join("lib").join("site_packs").join("data").is_dir() {
        return cwd.to_path_buf();
    }
    // Compile-time fallback to this checkout's root (5 levels above routes/).
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn repo_root_for(routes: &NativeRoutes) -> PathBuf {
    repo_root_from(&routes.data_dir(), &routes.project_root())
}

fn bundle_site_pack_dirs(repo_root: &Path) -> Vec<PathBuf> {
    let bundles_root = repo_root.join("bundles");
    let Ok(entries) = std::fs::read_dir(&bundles_root) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|p| p.join("site_packs"))
        .filter(|p| p.is_dir())
        .collect()
}

fn parse_pack_file(path: &Path, layer: &'static str) -> Option<LoadedSitePack> {
    let text = read_regular_nofollow_to_string_bounded(path, MAX_PACK_FILE_BYTES as usize).ok()?;
    let raw: Value = serde_json::from_str(&text).ok()?;
    let obj = raw.as_object()?;
    let id = obj.get("id")?.as_str()?.trim().to_owned();
    if !is_valid_pack_id(&id) {
        return None;
    }
    let name = obj.get("name")?.as_str()?.to_owned();
    let version = obj.get("version").and_then(Value::as_i64).unwrap_or(1);
    let routing_hint = obj
        .get("routing_hint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let domains: Vec<String> = obj
        .get("domains")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if domains.is_empty() {
        return None;
    }
    let aliases: Vec<String> = obj
        .get("aliases")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let auth = obj.get("auth").filter(|v| v.is_object()).cloned();
    let auth_projected = auth
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|a| a.get("project").and_then(Value::as_bool).unwrap_or(true));

    let ops_arr = obj.get("operations")?.as_array()?;
    let mut operations = Vec::with_capacity(ops_arr.len());
    for op in ops_arr {
        let op_obj = op.as_object()?;
        let op_name = op_obj.get("name")?.as_str()?;
        let op_desc = op_obj.get("description")?.as_str()?;
        let access = op_obj
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or("read");
        let timeout = op_obj.get("timeout").and_then(Value::as_i64).unwrap_or(30);
        operations.push(json!({
            "name": op_name,
            "description": op_desc,
            "access": access,
            "timeout": timeout,
        }));
    }

    Some(LoadedSitePack {
        id,
        name,
        version,
        domains,
        aliases,
        routing_hint,
        layer,
        auth_projected,
        auth,
        operations,
        raw_operations: ops_arr.clone(),
    })
}

pub(crate) fn repo_root_dir(routes: &NativeRoutes) -> PathBuf {
    repo_root_for(routes)
}

fn walk_step_objs<'a>(steps: &'a [Value], out: &mut Vec<&'a Map<String, Value>>) {
    for step in steps {
        let Some(obj) = step.as_object() else {
            continue;
        };
        out.push(obj);
        if obj.get("do").and_then(Value::as_str) == Some("try") {
            if let Some(sub) = obj.get("steps").and_then(Value::as_array) {
                walk_step_objs(sub, out);
            }
        }
    }
}

fn operation_required_capabilities(raw_steps: &[Value]) -> Vec<String> {
    let mut flat = Vec::new();
    walk_step_objs(raw_steps, &mut flat);
    let self_supplied = flat
        .iter()
        .any(|s| s.get("do").and_then(Value::as_str) == Some("research"));
    let mut caps: Vec<String> = Vec::new();
    for step in flat {
        let step_caps: &[&str] = match step.get("do").and_then(Value::as_str).unwrap_or("") {
            "navigate" => &["tabs"],
            "ensure_auth" | "try" => &[],
            "fill" => &["fill"],
            "press" => &["press"],
            "click" => &["click"],
            "wait" => &["wait"],
            "paginate" => &["scroll"],
            "research" => &["deep_collect", "network_body", "research_origin_guard"],
            "extract" => &["execute"],
            "normalize" => {
                if self_supplied || step.get("kind").and_then(Value::as_str) == Some("json_payload")
                {
                    &[]
                } else {
                    &["read", "snapshot"]
                }
            }
            _ => &[],
        };
        for cap in step_caps {
            if !caps.iter().any(|c| c == cap) {
                caps.push((*cap).to_owned());
            }
        }
    }
    caps
}

fn project_operation_input_schema(authored: &Value, raw_steps: &[Value]) -> Value {
    let mut schema = if authored.is_object() {
        authored.clone()
    } else {
        json!({"type": "object"})
    };
    let mut flat = Vec::new();
    walk_step_objs(raw_steps, &mut flat);
    let mut constraints: Map<String, Value> = Map::new();
    let mut apply_bound = |param_name: &str, min_val: i64, max_val: i64| {
        let entry = constraints
            .entry(param_name.to_owned())
            .or_insert_with(|| json!({"type": "integer"}));
        if let Some(obj) = entry.as_object_mut() {
            let next_min = obj
                .get("minimum")
                .and_then(Value::as_i64)
                .map_or(min_val, |prev| prev.max(min_val));
            let next_max = obj
                .get("maximum")
                .and_then(Value::as_i64)
                .map_or(max_val, |prev| prev.min(max_val));
            obj.insert("minimum".to_owned(), Value::from(next_min));
            obj.insert("maximum".to_owned(), Value::from(next_max));
        }
    };
    for step in flat {
        match step.get("do").and_then(Value::as_str).unwrap_or("") {
            "research" => {
                if let Some(p) = step
                    .get("max_pages_from_param")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    apply_bound(p, 1, 8);
                }
                if let Some(p) = step
                    .get("max_chars_from_param")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    apply_bound(p, 1000, 200_000);
                }
            }
            "paginate" => {
                if let Some(p) = step
                    .get("times_from_param")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let max_times = step.get("max_times").and_then(Value::as_i64).unwrap_or(1);
                    apply_bound(p, 1, max_times + 1);
                }
            }
            "normalize" => match step.get("kind").and_then(Value::as_str).unwrap_or("") {
                "search_records" => {
                    if let Some(p) = step
                        .get("limit_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let limit_max =
                            step.get("limit_max").and_then(Value::as_i64).unwrap_or(100);
                        apply_bound(p, 1, limit_max);
                    }
                }
                "detail" => {
                    let p = step
                        .get("max_chars_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("max_chars");
                    apply_bound(p, 1000, 200_000);
                }
                _ => {}
            },
            _ => {}
        }
    }
    if !constraints.is_empty() {
        if let Some(obj) = schema.as_object_mut() {
            let arr = obj
                .entry("allOf".to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(list) = arr.as_array_mut() {
                list.push(json!({"properties": constraints}));
            }
        }
    }
    schema
}

/// Project loaded site packs into `SiteAdapter.public_dict()` rows sorted by `id`
/// with offline health (mirrors `packages/tofu-browser/src(client_id="")`).
pub(crate) fn load_offline_adapter_rows_from(
    data_dir: &Path,
    project_root: &Path,
    config_dir: &Path,
) -> Vec<Value> {
    let mut packs = load_packs_from(data_dir, project_root, config_dir);
    packs.sort_by(|a, b| a.id.cmp(&b.id));
    let mut rows = Vec::with_capacity(packs.len());
    for pack in packs {
        let login_url = pack
            .auth
            .as_ref()
            .and_then(|a| a.get("login_url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let risk_notice = pack
            .auth
            .as_ref()
            .and_then(|a| a.get("risk_notice"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut commands = Vec::with_capacity(pack.raw_operations.len());
        for raw_op in &pack.raw_operations {
            let Some(op_obj) = raw_op.as_object() else {
                continue;
            };
            let Some(op_name) = op_obj.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(op_desc) = op_obj.get("description").and_then(Value::as_str) else {
                continue;
            };
            let access = op_obj
                .get("access")
                .and_then(Value::as_str)
                .unwrap_or("read");
            let raw_steps = op_obj
                .get("steps")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let authored_in = op_obj
                .get("input_schema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let input_schema = project_operation_input_schema(&authored_in, raw_steps);
            let output_schema = op_obj
                .get("output_schema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let required_capabilities = operation_required_capabilities(raw_steps);
            let session = op_obj
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("ephemeral");
            let window_mode = op_obj
                .get("window_mode")
                .and_then(Value::as_str)
                .unwrap_or("background");
            let timeout = op_obj.get("timeout").and_then(Value::as_i64).unwrap_or(30);
            let min_interval_s = op_obj
                .get("min_interval_s")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cooldown_s = op_obj
                .get("cooldown_s")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            commands.push(json!({
                "name": op_name,
                "description": op_desc,
                "access": access,
                "input_schema": input_schema,
                "output_schema": output_schema,
                "required_capabilities": required_capabilities,
                "session": session,
                "window_mode": window_mode,
                "timeout": timeout,
                "min_interval_s": min_interval_s,
                "cooldown_s": cooldown_s,
            }));
        }
        rows.push(json!({
            "id": pack.id,
            "name": pack.name,
            "domains": pack.domains,
            "aliases": pack.aliases,
            "commands": commands,
            "login_url": login_url,
            "risk_notice": risk_notice,
            "builtin": false,
            "version": pack.version,
            "routing_hint": pack.routing_hint,
            "health": {
                "status": "offline",
                "healthy": false,
                "missing_capabilities": [],
                "client_id": "",
            },
        }));
    }
    rows
}

async fn load_packs_async(routes: &NativeRoutes) -> Option<Vec<LoadedSitePack>> {
    let data_dir = routes.data_dir();
    let project_root = routes.project_root();
    let config_dir = routes.config_dir();
    match crate::spawn_blocking(move || load_packs_from(&data_dir, &project_root, &config_dir))
        .await
    {
        Ok(packs) => Some(packs),
        Err(err) => {
            eprintln!("[site_packs] load_packs task failed: {err}");
            None
        }
    }
}

fn load_packs_from(data_dir: &Path, project_root: &Path, config_dir: &Path) -> Vec<LoadedSitePack> {
    let repo_root = repo_root_from(data_dir, project_root);
    let core_dir = repo_root.join("lib").join("site_packs").join("data");
    let bundle_dirs = bundle_site_pack_dirs(&repo_root);
    let user_dir = config_dir.join("site_packs");

    let mut layers: Vec<(PathBuf, &'static str)> = Vec::new();
    layers.push((core_dir, "core"));
    for bdir in bundle_dirs {
        layers.push((bdir, "bundle"));
    }
    layers.push((user_dir, "user"));

    // Preserve insertion order with override semantics matching Python dict.
    let mut order: Vec<String> = Vec::new();
    let mut by_id: BTreeMap<String, LoadedSitePack> = BTreeMap::new();

    for (dir, layer) in layers {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();
        for file in files {
            if let Some(pack) = parse_pack_file(&file, layer) {
                if !by_id.contains_key(&pack.id) {
                    order.push(pack.id.clone());
                }
                by_id.insert(pack.id.clone(), pack);
            }
        }
    }

    if by_id.len() > MAX_PACKS {
        by_id.into_values().take(MAX_PACKS).collect()
    } else {
        order
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect()
    }
}

/// Project site-pack `auth` sections into `auth_sources` catalog entries
/// (mirrors `packages/tofu-browser/src`).
pub(crate) async fn pack_auth_catalog_async(
    routes: &NativeRoutes,
) -> Option<Vec<Map<String, Value>>> {
    let packs = load_packs_async(routes).await?;
    let mut order: Vec<String> = Vec::new();
    let mut by_domain: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for pack in packs {
        let Some(auth_obj) = pack.auth.as_ref().and_then(Value::as_object) else {
            continue;
        };
        if !auth_obj
            .get("project")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            continue;
        }
        let domain = auth_obj
            .get("domain")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| pack.domains.first().cloned().unwrap_or_default());
        if domain.is_empty() {
            continue;
        }
        let label = auth_obj
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&pack.name)
            .to_owned();
        let aliases = auth_obj
            .get("aliases")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let access_strategy = auth_obj
            .get("access_strategy")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("browser_first")
            .to_owned();
        let login_url = auth_obj
            .get("login_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let risk_note_key = auth_obj
            .get("risk_note_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let fields = auth_obj
            .get("fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut entry = Map::new();
        entry.insert("domain".to_owned(), Value::String(domain.clone()));
        entry.insert("label".to_owned(), Value::String(label));
        entry.insert("aliases".to_owned(), Value::Array(aliases));
        entry.insert("access_strategy".to_owned(), Value::String(access_strategy));
        entry.insert("login_url".to_owned(), Value::String(login_url));
        entry.insert("risk_note_key".to_owned(), Value::String(risk_note_key));
        entry.insert("fields".to_owned(), Value::Array(fields));

        if !by_domain.contains_key(&domain) {
            order.push(domain.clone());
        }
        by_domain.insert(domain, entry);
    }
    Some(
        order
            .into_iter()
            .filter_map(|d| by_domain.remove(&d))
            .collect(),
    )
}

fn is_valid_op_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Extract `{param}`, `{param|raw}`, `{param|floor:N}` placeholders matching `packages/tofu-browser/src`.
fn extract_template_params(template: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            if start < bytes.len() && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
                let mut end_name = start + 1;
                while end_name < bytes.len()
                    && (bytes[end_name].is_ascii_alphanumeric() || bytes[end_name] == b'_')
                {
                    end_name += 1;
                }
                let name = &template[start..end_name];
                if end_name < bytes.len() && bytes[end_name] == b'}' {
                    out.insert(name.to_owned());
                    i = end_name + 1;
                    continue;
                }
                if template[end_name..].starts_with("|raw}") {
                    out.insert(name.to_owned());
                    i = end_name + 5;
                    continue;
                }
                if let Some(after_floor) = template[end_name..].strip_prefix("|floor:") {
                    let digits_len = after_floor
                        .bytes()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    if digits_len > 0 && after_floor.as_bytes().get(digits_len) == Some(&b'}') {
                        out.insert(name.to_owned());
                        i = end_name + 7 + digits_len + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn validate_step(step: &Value, depth: usize) -> Result<(), String> {
    if depth > 4 {
        return Err("http-upload: nested try step depth exceeded".to_owned());
    }
    let Some(obj) = step.as_object() else {
        return Err("http-upload: step must be an object".to_owned());
    };
    let Some(do_kind) = obj.get("do").and_then(Value::as_str) else {
        return Err("http-upload: step requires 'do'".to_owned());
    };
    let check_keys = |allowed: &[&str]| -> Result<(), String> {
        for k in obj.keys() {
            if !allowed.contains(&k.as_str()) {
                return Err(format!(
                    "http-upload: step {do_kind} has unexpected property '{k}'"
                ));
            }
        }
        Ok(())
    };
    let check_str = |k: &str, min_l: usize, max_l: usize, required: bool| -> Result<(), String> {
        match obj.get(k) {
            None if !required => Ok(()),
            Some(Value::String(s)) => {
                let len = s.chars().count();
                if len < min_l || len > max_l {
                    Err(format!(
                        "http-upload: step {do_kind}.{k} length out of range"
                    ))
                } else {
                    Ok(())
                }
            }
            _ => Err(format!("http-upload: step {do_kind}.{k} must be a string")),
        }
    };
    let check_int = |k: &str, min_v: i64, max_v: i64| -> Result<(), String> {
        match obj.get(k) {
            None => Ok(()),
            Some(v) => match is_strict_int(v) {
                Some(n) if (min_v..=max_v).contains(&n) => Ok(()),
                _ => Err(format!("http-upload: step {do_kind}.{k} out of range")),
            },
        }
    };
    match do_kind {
        "navigate" => {
            check_keys(&["do", "url"])?;
            check_str("url", 1, 2048, true)?;
        }
        "ensure_auth" => {
            check_keys(&["do"])?;
        }
        "fill" => {
            check_keys(&["do", "value", "selector"])?;
            check_str("value", 0, 4096, true)?;
            check_str("selector", 1, 512, false)?;
        }
        "press" => {
            check_keys(&["do", "keys", "selector"])?;
            check_str("keys", 1, 64, true)?;
            check_str("selector", 0, 512, false)?;
        }
        "click" => {
            check_keys(&["do", "selector"])?;
            check_str("selector", 1, 512, true)?;
        }
        "wait" => {
            check_keys(&["do", "selector", "condition", "timeout", "optional"])?;
            check_str("selector", 1, 512, true)?;
            if let Some(c) = obj.get("condition") {
                if c.as_str() != Some("visible") {
                    return Err("http-upload: wait.condition must be 'visible'".to_owned());
                }
            }
            check_int("timeout", 1, 60)?;
            if let Some(opt) = obj.get("optional") {
                if !opt.is_boolean() {
                    return Err("http-upload: wait.optional must be a boolean".to_owned());
                }
            }
        }
        "paginate" => {
            check_keys(&["do", "mode", "amount", "times_from_param", "max_times"])?;
            if obj.get("mode").and_then(Value::as_str) != Some("scroll") {
                return Err("http-upload: paginate.mode must be 'scroll'".to_owned());
            }
            check_int("amount", 100, 5000)?;
            check_str("times_from_param", 1, 128, false)?;
            check_int("max_times", 1, 8)?;
        }
        "research" => {
            check_keys(&[
                "do",
                "url",
                "max_chars",
                "max_chars_from_param",
                "max_scrolls",
                "max_pages",
                "max_pages_from_param",
                "pagination",
            ])?;
            check_str("url", 1, 4096, true)?;
            check_int("max_chars", 1000, 200_000)?;
            check_str("max_chars_from_param", 1, 128, false)?;
            check_int("max_scrolls", 0, 8)?;
            check_int("max_pages", 1, 8)?;
            check_str("max_pages_from_param", 1, 128, false)?;
            if let Some(p) = obj.get("pagination") {
                if !matches!(p.as_str(), Some("auto" | "none")) {
                    return Err("http-upload: research.pagination must be auto|none".to_owned());
                }
            }
        }
        "extract" => {
            check_keys(&["do", "js", "args_from_params", "into"])?;
            check_str("js", 1, 8192, true)?;
            if !matches!(
                obj.get("into").and_then(Value::as_str),
                Some("candidates" | "fields" | "payload")
            ) {
                return Err(
                    "http-upload: extract.into must be candidates|fields|payload".to_owned(),
                );
            }
            if let Some(args) = obj.get("args_from_params") {
                let Some(arr) = args.as_array() else {
                    return Err("http-upload: extract.args_from_params must be an array".to_owned());
                };
                if arr.len() > 8
                    || arr.iter().any(|v| {
                        !v.as_str()
                            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 64)
                    })
                {
                    return Err("http-upload: invalid extract.args_from_params".to_owned());
                }
            }
        }
        "normalize" => {
            check_keys(&[
                "do",
                "kind",
                "query_from_param",
                "limit_from_param",
                "limit_max",
                "source_name",
                "max_chars_from_param",
                "max_chars_default",
                "data_field",
                "coverage_scope",
                "max_output_bytes",
                "fields",
            ])?;
            if !matches!(
                obj.get("kind").and_then(Value::as_str),
                Some("search_records" | "detail" | "json_payload")
            ) {
                return Err(
                    "http-upload: normalize.kind must be search_records|detail|json_payload"
                        .to_owned(),
                );
            }
            check_str("query_from_param", 1, 128, false)?;
            check_str("limit_from_param", 1, 128, false)?;
            check_int("limit_max", 1, 100)?;
            check_str("source_name", 0, 128, false)?;
            check_str("max_chars_from_param", 1, 128, false)?;
            check_int("max_chars_default", 1000, 200_000)?;
            check_str("data_field", 0, 64, false)?;
            check_str("coverage_scope", 0, 128, false)?;
            check_int("max_output_bytes", 1024, 262_144)?;
            if let Some(fields) = obj.get("fields") {
                let Some(fmap) = fields.as_object() else {
                    return Err("http-upload: normalize.fields must be an object".to_owned());
                };
                if fmap.len() > 16 {
                    return Err("http-upload: normalize.fields exceeds 16 properties".to_owned());
                }
                for fv in fmap.values() {
                    if let Some(n) = is_strict_int(fv) {
                        if !(1..=4096).contains(&n) {
                            return Err(
                                "http-upload: normalize.fields length out of range".to_owned()
                            );
                        }
                    } else if let Some(fo) = fv.as_object() {
                        if fo.get("type").and_then(Value::as_str) != Some("list") {
                            return Err(
                                "http-upload: normalize.fields object must have type='list'"
                                    .to_owned(),
                            );
                        }
                        for fk in fo.keys() {
                            if !matches!(fk.as_str(), "type" | "max_items" | "max_length") {
                                return Err(format!(
                                    "http-upload: invalid normalize.fields key '{fk}'"
                                ));
                            }
                        }
                        if let Some(mi) = fo.get("max_items") {
                            if !is_strict_int(mi).is_some_and(|n| (1..=100).contains(&n)) {
                                return Err(
                                    "http-upload: invalid normalize.fields.max_items".to_owned()
                                );
                            }
                        }
                        if let Some(ml) = fo.get("max_length") {
                            if !is_strict_int(ml).is_some_and(|n| (1..=4096).contains(&n)) {
                                return Err(
                                    "http-upload: invalid normalize.fields.max_length".to_owned()
                                );
                            }
                        }
                    } else {
                        return Err("http-upload: invalid normalize.fields entry".to_owned());
                    }
                }
            }
        }
        "try" => {
            check_keys(&["do", "steps"])?;
            let Some(sub) = obj.get("steps").and_then(Value::as_array) else {
                return Err("http-upload: try.steps must be an array".to_owned());
            };
            if sub.is_empty() || sub.len() > 16 {
                return Err("http-upload: try.steps must have 1..=16 items".to_owned());
            }
            for s in sub {
                validate_step(s, depth + 1)?;
            }
        }
        other => return Err(format!("http-upload: unknown step '{other}'")),
    }
    Ok(())
}

/// Validate a `tofu.site-pack/v1` manifest matching `contracts/site_pack_v1.schema.json`
/// and `packages/tofu-browser/src`.
fn validate_site_pack_manifest(raw: &Map<String, Value>) -> Result<String, String> {
    if raw.is_empty() {
        return Err("body must be a site pack manifest object".to_owned());
    }
    const TOP_KEYS: &[&str] = &[
        "pack",
        "id",
        "name",
        "version",
        "routing_hint",
        "domains",
        "aliases",
        "auth",
        "operations",
    ];
    for k in raw.keys() {
        if !TOP_KEYS.contains(&k.as_str()) {
            return Err(format!("http-upload: unexpected property '{k}'"));
        }
    }
    if raw.get("pack").and_then(Value::as_str) != Some("tofu.site-pack/v1") {
        return Err("http-upload: 'pack' must be 'tofu.site-pack/v1'".to_owned());
    }
    let Some(id) = raw.get("id").and_then(Value::as_str) else {
        return Err("http-upload: 'id' is required".to_owned());
    };
    if !is_valid_pack_id(id) {
        return Err("http-upload: invalid pack 'id'".to_owned());
    }
    let Some(name) = raw.get("name").and_then(Value::as_str) else {
        return Err("http-upload: 'name' is required".to_owned());
    };
    if name.is_empty() || name.chars().count() > 128 {
        return Err("http-upload: invalid pack 'name'".to_owned());
    }
    if let Some(v) = raw.get("version") {
        if !is_strict_int(v).is_some_and(|n| n >= 1) {
            return Err("http-upload: 'version' must be a positive integer".to_owned());
        }
    }
    if let Some(hint) = raw.get("routing_hint") {
        if !hint.as_str().is_some_and(|s| s.chars().count() <= 200) {
            return Err("http-upload: invalid 'routing_hint'".to_owned());
        }
    }
    let Some(domains) = raw.get("domains").and_then(Value::as_array) else {
        return Err("http-upload: 'domains' is required".to_owned());
    };
    if domains.is_empty()
        || domains.len() > 16
        || domains.iter().any(|d| {
            !d.as_str()
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 253)
        })
    {
        return Err("http-upload: invalid 'domains'".to_owned());
    }
    if let Some(aliases) = raw.get("aliases") {
        let Some(arr) = aliases.as_array() else {
            return Err("http-upload: 'aliases' must be an array".to_owned());
        };
        if arr.len() > 16
            || arr.iter().any(|a| {
                !a.as_str()
                    .is_some_and(|s| !s.is_empty() && s.chars().count() <= 64)
            })
        {
            return Err("http-upload: invalid 'aliases'".to_owned());
        }
    }
    let mut has_auth_login_url = false;
    if let Some(auth_val) = raw.get("auth") {
        let Some(auth) = auth_val.as_object() else {
            return Err("http-upload: 'auth' must be an object".to_owned());
        };
        const AUTH_KEYS: &[&str] = &[
            "login_url",
            "label",
            "aliases",
            "access_strategy",
            "domain",
            "project",
            "risk_notice",
            "risk_note_key",
            "fields",
        ];
        for k in auth.keys() {
            if !AUTH_KEYS.contains(&k.as_str()) {
                return Err(format!("http-upload: unexpected auth property '{k}'"));
            }
        }
        let Some(login_url) = auth.get("login_url").and_then(Value::as_str) else {
            return Err("http-upload: auth.login_url is required".to_owned());
        };
        if login_url.is_empty() || login_url.chars().count() > 2048 {
            return Err("http-upload: invalid auth.login_url".to_owned());
        }
        has_auth_login_url = true;
        if let Some(lbl) = auth.get("label") {
            if !lbl.as_str().is_some_and(|s| s.chars().count() <= 128) {
                return Err("http-upload: invalid auth.label".to_owned());
            }
        }
        if let Some(als) = auth.get("aliases") {
            let Some(arr) = als.as_array() else {
                return Err("http-upload: auth.aliases must be an array".to_owned());
            };
            if arr.len() > 16
                || arr.iter().any(|a| {
                    !a.as_str()
                        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 253)
                })
            {
                return Err("http-upload: invalid auth.aliases".to_owned());
            }
        }
        if let Some(strat) = auth.get("access_strategy") {
            if !matches!(
                strat.as_str(),
                Some("browser_first" | "cookies_replay" | "public")
            ) {
                return Err("http-upload: invalid auth.access_strategy".to_owned());
            }
        }
        if let Some(dom) = auth.get("domain") {
            if !dom
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 253)
            {
                return Err("http-upload: invalid auth.domain".to_owned());
            }
        }
        if let Some(proj) = auth.get("project") {
            if !proj.is_boolean() {
                return Err("http-upload: auth.project must be boolean".to_owned());
            }
        }
        if let Some(rn) = auth.get("risk_notice") {
            if !rn.as_str().is_some_and(|s| s.chars().count() <= 512) {
                return Err("http-upload: invalid auth.risk_notice".to_owned());
            }
        }
        if let Some(rnk) = auth.get("risk_note_key") {
            if !rnk.as_str().is_some_and(|s| s.chars().count() <= 128) {
                return Err("http-upload: invalid auth.risk_note_key".to_owned());
            }
        }
        if let Some(fields) = auth.get("fields") {
            let Some(arr) = fields.as_array() else {
                return Err("http-upload: auth.fields must be an array".to_owned());
            };
            if arr.len() > 64 {
                return Err("http-upload: auth.fields exceeds 64 items".to_owned());
            }
            for f in arr {
                let Some(fo) = f.as_object() else {
                    return Err("http-upload: auth.fields entry must be object".to_owned());
                };
                if fo.len() != 2
                    || !fo
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
                    || !matches!(
                        fo.get("importance").and_then(Value::as_str),
                        Some("required" | "recommended" | "optional")
                    )
                {
                    return Err("http-upload: invalid auth.fields entry".to_owned());
                }
            }
        }
    }

    let Some(ops) = raw.get("operations").and_then(Value::as_array) else {
        return Err("http-upload: 'operations' is required".to_owned());
    };
    if ops.is_empty() || ops.len() > 16 {
        return Err("http-upload: 'operations' must have 1..=16 items".to_owned());
    }
    const OP_KEYS: &[&str] = &[
        "name",
        "description",
        "access",
        "input_schema",
        "output_schema",
        "session",
        "window_mode",
        "timeout",
        "min_interval_s",
        "cooldown_s",
        "steps",
    ];
    let mut seen_ops: HashSet<String> = HashSet::new();
    for op_val in ops {
        let Some(op) = op_val.as_object() else {
            return Err("http-upload: operation must be an object".to_owned());
        };
        for k in op.keys() {
            if !OP_KEYS.contains(&k.as_str()) {
                return Err(format!("http-upload: unexpected operation property '{k}'"));
            }
        }
        let Some(op_name) = op.get("name").and_then(Value::as_str) else {
            return Err("http-upload: operation.name is required".to_owned());
        };
        if !is_valid_op_name(op_name) {
            return Err(format!("http-upload: invalid operation name '{op_name}'"));
        }
        if !seen_ops.insert(op_name.to_owned()) {
            return Err(format!("http-upload: duplicate operation '{op_name}'"));
        }
        let where_op = format!("http-upload: operation '{op_name}'");
        if !op
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 512)
        {
            return Err(format!("{where_op}: invalid description"));
        }
        let access = match op.get("access") {
            None => "read",
            Some(Value::String(s)) if matches!(s.as_str(), "read" | "write") => s.as_str(),
            _ => return Err(format!("{where_op}: invalid access")),
        };
        if let Some(sess) = op.get("session") {
            if !matches!(sess.as_str(), Some("ephemeral" | "persistent")) {
                return Err(format!("{where_op}: invalid session"));
            }
        }
        if let Some(wm) = op.get("window_mode") {
            if !matches!(wm.as_str(), Some("background" | "active" | "current")) {
                return Err(format!("{where_op}: invalid window_mode"));
            }
        }
        if let Some(t) = op.get("timeout") {
            if !is_strict_int(t).is_some_and(|n| (1..=300).contains(&n)) {
                return Err(format!("{where_op}: invalid timeout"));
            }
        }
        if let Some(mi) = op.get("min_interval_s") {
            if !is_strict_int(mi).is_some_and(|n| (0..=60).contains(&n)) {
                return Err(format!("{where_op}: invalid min_interval_s"));
            }
        }
        if let Some(cd) = op.get("cooldown_s") {
            if !is_strict_int(cd).is_some_and(|n| (0..=600).contains(&n)) {
                return Err(format!("{where_op}: invalid cooldown_s"));
            }
        }
        if let Some(in_s) = op.get("input_schema") {
            let Some(in_obj) = in_s.as_object() else {
                return Err(format!("{where_op}: input_schema must be an object"));
            };
            if let Some(t) = in_obj.get("type") {
                if t.as_str() != Some("object") {
                    return Err(format!("{where_op}: input_schema.type must be 'object'"));
                }
            }
            if serde_json::to_string(in_s).map_or(usize::MAX, |s| s.len()) > MAX_INLINE_SCHEMA_CHARS
            {
                return Err(format!(
                    "{where_op}: input_schema exceeds the inline schema budget"
                ));
            }
        }
        if let Some(out_s) = op.get("output_schema") {
            let Some(out_obj) = out_s.as_object() else {
                return Err(format!("{where_op}: output_schema must be an object"));
            };
            if !out_obj.is_empty()
                && !matches!(
                    out_obj.get("type").and_then(Value::as_str),
                    Some("object" | "array" | "string" | "number" | "integer" | "boolean")
                )
            {
                return Err(format!("{where_op}: invalid output_schema"));
            }
            if serde_json::to_string(out_s).map_or(usize::MAX, |s| s.len())
                > MAX_INLINE_SCHEMA_CHARS
            {
                return Err(format!(
                    "{where_op}: output_schema exceeds the inline schema budget"
                ));
            }
        }
        let Some(steps) = op.get("steps").and_then(Value::as_array) else {
            return Err(format!("{where_op}: steps is required"));
        };
        if steps.is_empty() || steps.len() > 32 {
            return Err(format!("{where_op}: steps must have 1..=32 items"));
        }
        for s in steps {
            validate_step(s, 0)?;
        }

        // Semantic checks matching `packages/tofu-browser/src`.
        let params: HashSet<String> = op
            .get("input_schema")
            .and_then(|s| s.get("properties"))
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let mut flat = Vec::new();
        walk_step_objs(steps, &mut flat);
        let kinds: HashSet<&str> = flat
            .iter()
            .filter_map(|s| s.get("do").and_then(Value::as_str))
            .collect();
        let extracted_slots: HashSet<&str> = flat
            .iter()
            .filter(|s| s.get("do").and_then(Value::as_str) == Some("extract"))
            .filter_map(|s| s.get("into").and_then(Value::as_str))
            .collect();
        if kinds.contains("ensure_auth") && !has_auth_login_url {
            return Err(format!(
                "{where_op}: ensure_auth requires the pack auth section"
            ));
        }
        if kinds.contains("click") && access != "write" {
            return Err(format!(
                "{where_op}: click is a mutation and requires access=\"write\""
            ));
        }
        for step in &flat {
            let do_kind = step.get("do").and_then(Value::as_str).unwrap_or("");
            let mut referenced: HashSet<String> = HashSet::new();
            if matches!(do_kind, "navigate" | "research") {
                if let Some(u) = step.get("url").and_then(Value::as_str) {
                    referenced.extend(extract_template_params(u));
                }
            } else if do_kind == "fill" {
                if let Some(v) = step.get("value").and_then(Value::as_str) {
                    referenced.extend(extract_template_params(v));
                }
            } else if do_kind == "extract" {
                if let Some(arr) = step.get("args_from_params").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            referenced.insert(s.to_owned());
                        }
                    }
                }
            }
            for k in [
                "times_from_param",
                "query_from_param",
                "limit_from_param",
                "max_chars_from_param",
                "max_pages_from_param",
            ] {
                if let Some(p) = step
                    .get(k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    referenced.insert(p.to_owned());
                }
            }
            let mut unknown: Vec<String> = referenced
                .into_iter()
                .filter(|r| !params.contains(r))
                .collect();
            if !unknown.is_empty() {
                unknown.sort();
                return Err(format!(
                    "{where_op}: step {do_kind} references params not in input_schema: {}",
                    unknown.join(", ")
                ));
            }
            if do_kind == "normalize" {
                match step.get("kind").and_then(Value::as_str) {
                    Some("search_records") => {
                        for k in ["query_from_param", "limit_from_param", "source_name"] {
                            if !step
                                .get(k)
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty())
                            {
                                return Err(format!(
                                    "{where_op}: search_records normalize requires {k}"
                                ));
                            }
                        }
                    }
                    Some("detail") => {
                        if step.contains_key("fields") && !extracted_slots.contains("fields") {
                            return Err(format!(
                                "{where_op}: detail fields require an extract into \"fields\" step"
                            ));
                        }
                    }
                    Some("json_payload")
                        if !extracted_slots.contains("payload") && !kinds.contains("research") =>
                    {
                        return Err(format!(
                            "{where_op}: json_payload normalize requires an extract into \"payload\" or a research step"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(id.to_owned())
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::POST && path == "/api/v4/site-packs" {
        return true;
    }
    if *method == Method::DELETE {
        if let Some(rest) = path.strip_prefix("/api/v4/site-packs/") {
            return !rest.is_empty() && !rest.contains('/');
        }
    }
    false
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/site-packs" && matches!(method, &Method::GET | &Method::HEAD) {
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        let Some(loaded) = load_packs_async(routes).await else {
            return Some(v4_internal_error(
                method,
                "Failed to load site packs",
                path,
                request_id,
            ));
        };
        let packs: Vec<Value> = loaded.into_iter().map(|p| p.to_row()).collect();
        let count = packs.len();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "packs": packs, "count": count }),
            request_id,
        ));
    }

    if path == "/api/v4/site-packs" && *method == Method::POST {
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        if !principal.is_some_and(|ctx| ctx.has_scope("admin")) {
            return Some(v4_forbidden(
                method,
                "Admin scope required",
                path,
                request_id,
            ));
        }
        let data = match parse_json_body(body, headers, false, false, None) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let pack_id = match validate_site_pack_manifest(&data) {
            Ok(id) => id,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let Some(before_packs) = load_packs_async(routes).await else {
            return Some(v4_internal_error(
                method,
                "Failed to load site packs",
                path,
                request_id,
            ));
        };
        let before = before_packs.into_iter().find(|p| p.id == pack_id);
        let overridden = before.as_ref().is_some_and(|p| p.layer != "user");
        let target = routes
            .config_dir()
            .join("site_packs")
            .join(format!("{pack_id}.json"));
        let target_for_write = target.clone();
        let write_res = crate::spawn_blocking(move || {
            update_json_file_atomic(
                &target_for_write,
                Value::Null,
                true,
                move |_| -> Result<(Option<Value>, ()), ()> { Ok((Some(Value::Object(data)), ())) },
            )
        })
        .await;
        match write_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                eprintln!(
                    "[site_packs] persist failed pack_id={pack_id} path={} request_id={request_id} detail={err:?}",
                    target.display()
                );
                return Some(v4_internal_error(
                    method,
                    "Failed to persist site pack",
                    path,
                    request_id,
                ));
            }
            Err(err) => {
                eprintln!(
                    "[site_packs] persist task failed pack_id={pack_id} path={} request_id={request_id} detail={err:?}",
                    target.display()
                );
                return Some(v4_internal_error(
                    method,
                    "Failed to persist site pack",
                    path,
                    request_id,
                ));
            }
        }
        let Some(after_packs) = load_packs_async(routes).await else {
            return Some(v4_internal_error(
                method,
                "Failed to load site packs",
                path,
                request_id,
            ));
        };
        let installed = after_packs
            .into_iter()
            .find(|p| p.id == pack_id)
            .map(|p| p.to_row())
            .unwrap_or_else(|| json!({"id": pack_id}));
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "pack": installed,
                "overridden_core_or_bundle": overridden,
            }),
            request_id,
        ));
    }

    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/site-packs/") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                if require_owner_id(principal).is_none() {
                    return Some(v4_unauthorized(method, path, request_id));
                }
                if !principal.is_some_and(|ctx| ctx.has_scope("admin")) {
                    return Some(v4_forbidden(
                        method,
                        "Admin scope required",
                        path,
                        request_id,
                    ));
                }
                let pack_id = percent_decode_segment(raw_id)?;
                if !is_valid_pack_id(&pack_id) {
                    return Some(v4_not_found(
                        method,
                        &format!("no user-tier site pack: {pack_id}"),
                        path,
                        request_id,
                    ));
                }
                let target = routes
                    .config_dir()
                    .join("site_packs")
                    .join(format!("{pack_id}.json"));
                if !tokio::fs::metadata(&target)
                    .await
                    .is_ok_and(|m| m.is_file())
                {
                    return Some(v4_not_found(
                        method,
                        &format!("no user-tier site pack: {pack_id}"),
                        path,
                        request_id,
                    ));
                }
                if let Err(err) = tokio::fs::remove_file(&target).await {
                    return Some(delete_pack_io_error_response(
                        method, path, request_id, &pack_id, &target, &err,
                    ));
                }
                let Some(after_packs) = load_packs_async(routes).await else {
                    return Some(v4_internal_error(
                        method,
                        "Failed to load site packs",
                        path,
                        request_id,
                    ));
                };
                let restored = after_packs
                    .into_iter()
                    .find(|p| p.id == pack_id)
                    .map(|p| p.to_row());
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "deleted": pack_id,
                        "core_or_bundle_restored": restored,
                    }),
                    request_id,
                ));
            }
        }
    }

    None
}

fn delete_pack_io_error_response(
    method: &Method,
    path: &str,
    request_id: &str,
    pack_id: &str,
    target: &Path,
    err: &std::io::Error,
) -> Response<BoxBody> {
    if err.kind() == std::io::ErrorKind::NotFound {
        return v4_not_found(
            method,
            &format!("no user-tier site pack: {pack_id}"),
            path,
            request_id,
        );
    }
    eprintln!(
        "[site_packs] delete failed pack_id={pack_id} path={} request_id={request_id} detail={err}",
        target.display()
    );
    v4_internal_error(method, "Failed to delete site pack", path, request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{local_admin_context, AuthContext};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn principal(scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "k".into(),
            name: "u".into(),
            scopes: scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    #[tokio::test]
    async fn site_packs_mutations_require_admin_while_get_stays_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let member = principal(&["capabilities", "chat"]);
        let admin = principal(&["admin"]);
        let open = local_admin_context();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );

        assert_eq!(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/site-packs",
                &HeaderMap::new(),
                b"",
                Some(&member),
                "r1"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/site-packs",
                &headers,
                b"{}",
                Some(&member),
                "r2"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            handle(
                &routes,
                &Method::DELETE,
                "/api/v4/site-packs/demo",
                &HeaderMap::new(),
                b"",
                Some(&member),
                "r3"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        // Admin and open-mode principals pass the scope gate (reaching 400/404 validation).
        assert_eq!(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/site-packs",
                &headers,
                b"{}",
                Some(&admin),
                "r4"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            handle(
                &routes,
                &Method::DELETE,
                "/api/v4/site-packs/demo",
                &HeaderMap::new(),
                b"",
                Some(&open),
                "r5"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::NOT_FOUND
        );
        // Admin can delete an existing user-tier site pack via async fs and blocking pack reload.
        let user_dir = routes.config_dir().join("site_packs");
        std::fs::create_dir_all(&user_dir).unwrap();
        let demo_path = user_dir.join("demo.json");
        std::fs::write(&demo_path, b"{}").unwrap();
        assert_eq!(
            handle(
                &routes,
                &Method::DELETE,
                "/api/v4/site-packs/demo",
                &HeaderMap::new(),
                b"",
                Some(&open),
                "r6"
            )
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );
        assert!(!demo_path.exists());
    }

    #[tokio::test]
    async fn post_site_pack_persist_failure_returns_500_without_debug_formatting() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        std::fs::create_dir_all(
            routes
                .config_dir()
                .join("site_packs")
                .join("demo_fail.json"),
        )
        .unwrap();
        let admin = principal(&["admin"]);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        let valid_pack = json!({
            "pack": "tofu.site-pack/v1",
            "id": "demo_fail",
            "name": "Demo Fail",
            "version": 1,
            "domains": ["example.org"],
            "operations": [{
                "name": "open-home",
                "description": "Navigate",
                "access": "read",
                "steps": [{"do": "navigate", "url": "https://example.org/"}]
            }]
        });
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/site-packs",
            &headers,
            serde_json::to_vec(&valid_pack).unwrap().as_slice(),
            Some(&admin),
            "r-persist-fail",
        )
        .await
        .expect("matched POST site-packs");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        let tmp_str = tmp.path().to_string_lossy();
        assert!(!text.contains("Io("), "leaked Debug Io: {text}");
        assert!(!text.contains("os error"), "leaked os error: {text}");
        assert!(!text.contains(tmp_str.as_ref()), "leaked path: {text}");
    }

    #[tokio::test]
    async fn delete_site_pack_maps_missing_to_404_and_io_error_to_500_without_leaking_os_error() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let admin = principal(&["admin"]);

        let missing = handle(
            &routes,
            &Method::DELETE,
            "/api/v4/site-packs/missing_pack",
            &HeaderMap::new(),
            b"",
            Some(&admin),
            "r-del-missing",
        )
        .await
        .expect("matched DELETE site-packs");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Concurrent-removal NotFound on `remove_file` maps to 404, while other I/O errors
        // map to 500 with a static message (never leaking raw OS text or filesystem paths).
        let not_found_resp = delete_pack_io_error_response(
            &Method::DELETE,
            "/api/v4/site-packs/raced_pack",
            "r-del-race",
            "raced_pack",
            Path::new("/secret/internal/raced_pack.json"),
            &std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No such file or directory (os error 2)",
            ),
        );
        assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);

        let perm_resp = delete_pack_io_error_response(
            &Method::DELETE,
            "/api/v4/site-packs/denied_pack",
            "r-del-perm",
            "denied_pack",
            Path::new("/secret/internal/denied_pack.json"),
            &std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            ),
        );
        assert_eq!(perm_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let perm_bytes = perm_resp.into_body().collect().await.unwrap().to_bytes();
        let perm_text = String::from_utf8_lossy(&perm_bytes);
        assert!(
            !perm_text.contains("os error"),
            "leaked os error: {perm_text}"
        );
        assert!(
            !perm_text.contains("Permission denied"),
            "leaked OS permission message: {perm_text}"
        );
        assert!(
            !perm_text.contains("/secret/internal"),
            "leaked path: {perm_text}"
        );

        #[cfg(unix)]
        if !rustix::process::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;

            struct RestoreMode(PathBuf);
            impl Drop for RestoreMode {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                }
            }

            let user_dir = routes.config_dir().join("site_packs");
            std::fs::create_dir_all(&user_dir).unwrap();
            let target = user_dir.join("locked_pack.json");
            std::fs::write(&target, b"{}").unwrap();
            std::fs::set_permissions(&user_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let _restore = RestoreMode(user_dir.clone());

            let resp = handle(
                &routes,
                &Method::DELETE,
                "/api/v4/site-packs/locked_pack",
                &HeaderMap::new(),
                b"",
                Some(&admin),
                "r-del-io-fail",
            )
            .await
            .expect("matched DELETE site-packs");
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&bytes);
            let tmp_str = tmp.path().to_string_lossy();
            assert!(!text.contains("os error"), "leaked os error: {text}");
            assert!(
                !text.contains("Permission denied"),
                "leaked OS permission message: {text}"
            );
            assert!(!text.contains(tmp_str.as_ref()), "leaked path: {text}");
        }
    }

    #[test]
    fn parse_pack_file_rejects_symlink_and_oversized_and_preserves_normal() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(parse_pack_file(&tmp.path().join("missing.json"), "user").is_none());

        let normal = tmp.path().join("demo.json");
        std::fs::write(
            &normal,
            r#"{"id":"demo_pack","name":"Demo","domains":["example.com"],"operations":[]}"#,
        )
        .unwrap();
        let pack = parse_pack_file(&normal, "user").expect("regular site pack parses");
        assert_eq!(pack.id, "demo_pack");

        let oversized = tmp.path().join("oversized.json");
        let prefix =
            r#"{"id":"demo_pack","name":"Demo","domains":["example.com"],"operations":[],"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(MAX_PACK_FILE_BYTES as usize + 1 - prefix.len() - suffix.len());
        std::fs::write(&oversized, format!("{prefix}{pad}{suffix}")).unwrap();
        assert!(
            parse_pack_file(&oversized, "user").is_none(),
            "oversized site pack must be rejected"
        );

        #[cfg(unix)]
        {
            let link = tmp.path().join("demo-link.json");
            std::os::unix::fs::symlink(&normal, &link).unwrap();
            assert!(
                parse_pack_file(&link, "user").is_none(),
                "symlinked site pack must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parse_pack_file_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pack.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let fifo_bg = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(parse_pack_file(&fifo_bg, "user").is_none());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_none) => assert!(is_none, "FIFO site pack must be rejected"),
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("parse_pack_file blocked on FIFO");
            }
        }
    }
}
