//! Native Rust handlers for three-layer site-pack management
//! (mirrors `routes/api_v1/site_packs.py` + `lib/site_packs/_loader.py`):
//! - `GET` / `HEAD` `/api/v4/site-packs`
//! - `DELETE` `/api/v4/site-packs/{pack_id}`
//!
//! Layers are resolved in exact precedence order:
//! `lib/site_packs/data/` (core) < `bundles/*/site_packs/` (bundle) <
//! `<data_dir>/config/site_packs/` (user).
//! Also exports `pack_auth_catalog()` for `routes/auth_sources.rs`.

use crate::routes::{
    percent_decode_segment, v4_bad_request, v4_conditional_read_response, v4_json_response,
    v4_not_found, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_PACKS: usize = 64;
const MAX_PACK_FILE_BYTES: u64 = 262_144;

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

fn repo_root_for(routes: &NativeRoutes) -> PathBuf {
    // Derive checkout root from `<data_dir>/..` when `lib/site_packs/data` exists
    // there, otherwise fall back to `project_root()`.
    let data = routes.data_dir();
    if let Some(parent) = data.parent() {
        if parent.join("lib").join("site_packs").join("data").is_dir() {
            return parent.to_path_buf();
        }
    }
    let cwd = routes.project_root();
    if cwd.join("lib").join("site_packs").join("data").is_dir() {
        return cwd;
    }
    // Compile-time fallback to this checkout's root (5 levels above routes/).
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(cwd)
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
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_PACK_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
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
    })
}

pub(crate) fn load_packs(routes: &NativeRoutes) -> Vec<LoadedSitePack> {
    let repo_root = repo_root_for(routes);
    let core_dir = repo_root.join("lib").join("site_packs").join("data");
    let bundle_dirs = bundle_site_pack_dirs(&repo_root);
    let user_dir = routes.config_dir().join("site_packs");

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
/// (mirrors `lib/site_packs/_loader.py:pack_auth_catalog`).
pub(crate) fn pack_auth_catalog(routes: &NativeRoutes) -> Vec<Map<String, Value>> {
    let mut order: Vec<String> = Vec::new();
    let mut by_domain: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for pack in load_packs(routes) {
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
    order
        .into_iter()
        .filter_map(|d| by_domain.remove(&d))
        .collect()
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::DELETE {
        if let Some(rest) = path.strip_prefix("/api/v4/site-packs/") {
            return !rest.is_empty() && !rest.contains('/');
        }
    }
    false
}

pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/site-packs" && matches!(method, &Method::GET | &Method::HEAD) {
        let packs: Vec<Value> = load_packs(routes).into_iter().map(|p| p.to_row()).collect();
        let count = packs.len();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "packs": packs, "count": count }),
            request_id,
        ));
    }

    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/site-packs/") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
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
                if !target.is_file() {
                    return Some(v4_not_found(
                        method,
                        &format!("no user-tier site pack: {pack_id}"),
                        path,
                        request_id,
                    ));
                }
                if let Err(err) = std::fs::remove_file(&target) {
                    return Some(v4_bad_request(
                        method,
                        &format!("could not delete pack: {err}"),
                        path,
                        request_id,
                    ));
                }
                let restored = load_packs(routes)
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
