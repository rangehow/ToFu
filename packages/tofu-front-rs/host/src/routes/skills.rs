//! Native Rust handlers for the Skill-package API surface
//! (mirrors `routes/api_v1/skills.py`, `lib/skills/settings.py`,
//! `lib/skills/registry.py`, `lib/skills/paths.py`, `lib/skills/env.py`,
//! `lib/skills/load.py`, and `lib/skills/catalog.py`):
//! - `GET` / `HEAD` `/api/v4/skills`
//! - `GET` / `HEAD` `/api/v4/skills/catalog`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/files`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/env`
//! - `DELETE` `/api/v4/skills/{skill_id}/env/{env_name}`
//! - `POST` `/api/v4/skills/{skill_id}/toggle`
//! - `DELETE` `/api/v4/skills/{skill_id}`
//! - `POST` `/api/v4/skills/{skill_id}/scope`
//!
//! Intentionally kept proxied to Python:
//! - `PUT /api/v4/skills/{skill_id}/env` (Fernet vault encryption)
//! - `POST /api/v4/skills/install` (multipart zip extraction + validator)
//! - `GET /api/v4/skills/catalog/search` & `POST /api/v4/skills/catalog/install`
//!   (outbound ClawHub/HTTPS fetch + zip installer)
//! Installed packages use the native frontmatter and sidecar policy readers.

#[cfg(target_os = "linux")]
mod install_zip;

use crate::auth::AuthContext;
use crate::routes::memory::{
    coerce_str_list, memory_fs_mutex, parse_frontmatter, py_title_case, run_storage_migrations,
    value_as_py_str, which_binary,
};
use crate::routes::multipart::{multipart_boundary, parse_multipart, parse_zip_directory};
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id, sha256_hex,
    sort_json_value, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_internal_error, v4_json_response, v4_not_found, v4_payload_too_large, v4_problem_with_code,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PERSONAL_USER_ID: i64 = 1;
const SKILL_MD_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SKILL_ROOT_MAX_PACKAGES: usize = 2_000;
const SKILL_ROOT_MAX_SCANNED_ENTRIES: usize = 4_096;
const MANIFEST_MAX_FILES: usize = 2_000;
const MANIFEST_MAX_DIRECTORIES: usize = 2_000;
const MANIFEST_MAX_SCANNED_ENTRIES: usize = 6_000;

const PROJECT_SKILL_SUBDIRS: [&str; 4] = [
    ".tofu/skills",
    ".agents/skills",
    ".codex/skills",
    "bundles/meituan/skills",
];

const RESERVED_SKILL_IDS: [&str; 2] = ["catalog", "install"];

const SCRIPT_EXTS: [&str; 12] = [
    ".py", ".sh", ".bash", ".zsh", ".js", ".mjs", ".ts", ".rb", ".pl", ".ps1", ".bat", ".cmd",
];
const DOC_EXTS: [&str; 7] = [".md", ".markdown", ".txt", ".rst", ".pdf", ".html", ".htm"];
const CONFIG_EXTS: [&str; 7] = [".json", ".yaml", ".yml", ".toml", ".ini", ".cfg", ".env"];

static SEALED_CATALOG: OnceLock<Vec<Value>> = OnceLock::new();

fn sealed_catalog() -> Vec<Value> {
    SEALED_CATALOG
        .get_or_init(|| {
            serde_json::from_str::<Vec<Value>>(include_str!("skills_catalog.json"))
                .unwrap_or_default()
        })
        .clone()
}

enum SkillsRoute {
    List,
    Install,
    Catalog,
    CatalogSearch,
    CatalogInstall,
    Delete(String),
    Toggle(String),
    Scope(String),
    Files(String),
    EnvList(String),
    EnvDelete(String, String),
}

fn match_route(path: &str) -> Option<SkillsRoute> {
    if path == "/api/v4/skills" {
        return Some(SkillsRoute::List);
    }
    if path == "/api/v4/skills/install" {
        return Some(SkillsRoute::Install);
    }
    if path == "/api/v4/skills/catalog" {
        return Some(SkillsRoute::Catalog);
    }
    if path == "/api/v4/skills/catalog/search" {
        return Some(SkillsRoute::CatalogSearch);
    }
    if path == "/api/v4/skills/catalog/install" {
        return Some(SkillsRoute::CatalogInstall);
    }
    let rest = path.strip_prefix("/api/v4/skills/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    let skill_id = percent_decode_segment(parts.first().copied()?)?;
    if skill_id.is_empty() || RESERVED_SKILL_IDS.contains(&skill_id.as_str()) {
        return None;
    }
    match parts.as_slice() {
        [_] => Some(SkillsRoute::Delete(skill_id)),
        [_, "toggle"] => Some(SkillsRoute::Toggle(skill_id)),
        [_, "scope"] => Some(SkillsRoute::Scope(skill_id)),
        [_, "files"] => Some(SkillsRoute::Files(skill_id)),
        [_, "env"] => Some(SkillsRoute::EnvList(skill_id)),
        [_, "env", raw_env] => {
            let env_name = percent_decode_segment(raw_env)?;
            if env_name.is_empty() {
                None
            } else {
                Some(SkillsRoute::EnvDelete(skill_id, env_name))
            }
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(SkillsRoute::Install | SkillsRoute::CatalogInstall) => *method == Method::POST,
        Some(SkillsRoute::Delete(_)) => *method == Method::DELETE,
        Some(SkillsRoute::Toggle(_)) | Some(SkillsRoute::Scope(_)) => *method == Method::POST,
        Some(SkillsRoute::EnvList(_)) => *method == Method::PUT,
        Some(SkillsRoute::EnvDelete(_, _)) => *method == Method::DELETE,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        SkillsRoute::List => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_list(routes, method, path, query, headers, principal, request_id).await
        }
        SkillsRoute::Install => {
            if *method != Method::POST {
                return None;
            }
            handle_install(
                routes, method, path, query, headers, body, principal, request_id,
            )
            .await
        }
        SkillsRoute::Catalog => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_catalog(routes, method, path, query, headers, principal, request_id).await
        }
        SkillsRoute::CatalogSearch => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_catalog_search(method, path, query, principal, request_id)
        }
        SkillsRoute::CatalogInstall => {
            if *method != Method::POST {
                return None;
            }
            handle_catalog_install(method, path, query, headers, body, principal, request_id)
        }
        SkillsRoute::Files(skill_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_files(
                routes, method, path, &skill_id, query, headers, principal, request_id,
            )
            .await
        }
        SkillsRoute::EnvList(skill_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_env_list(
                    routes, method, path, &skill_id, query, headers, principal, request_id,
                )
                .await
            }
            Method::PUT => {
                handle_env_put(
                    routes, method, path, &skill_id, query, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        SkillsRoute::EnvDelete(skill_id, env_name) => {
            if *method != Method::DELETE {
                return None;
            }
            handle_env_delete(
                routes, method, path, &skill_id, &env_name, query, principal, request_id,
            )
            .await
        }
        SkillsRoute::Toggle(skill_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_toggle(
                routes, method, path, &skill_id, query, headers, body, principal, request_id,
            )
            .await
        }
        SkillsRoute::Delete(skill_id) => {
            if *method != Method::DELETE {
                return None;
            }
            handle_delete(
                routes, method, path, &skill_id, query, principal, request_id,
            )
            .await
        }
        SkillsRoute::Scope(skill_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_scope(
                routes, method, path, &skill_id, query, headers, body, principal, request_id,
            )
            .await
        }
    }
}

// ── Shared helpers ──────────────────────────────────────────────────────

fn decode_proxy_path_arg(query: Option<&str>, name: &str) -> Option<String> {
    let mut raw = query_param(query, name)?.trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    for _ in 0..3 {
        let low = raw.to_ascii_lowercase();
        if !low.contains("%2f") && !low.contains("%5c") && !low.contains("%25") {
            break;
        }
        if Path::new(&raw).exists() {
            break;
        }
        let Some(decoded) = percent_decode_segment(&raw) else {
            break;
        };
        if decoded == raw {
            break;
        }
        raw = decoded;
    }
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(super) fn owner_global_skills_dir(data_dir: &Path, owner_user_id: i64) -> PathBuf {
    data_dir
        .join("skills")
        .join("users")
        .join(owner_user_id.to_string())
}

fn server_global_skills_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills").join("global")
}

fn resolve_realpath_lossy(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // Resolve deepest existing ancestor, then append remaining components.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_owned());
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => break,
        }
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    base
}

fn skill_scan_dirs(
    data_dir: &Path,
    project_path: Option<&str>,
    owner_user_id: i64,
) -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    let owner_dir = owner_global_skills_dir(data_dir, owner_user_id);
    out.push((owner_dir.clone(), "global"));
    if owner_user_id == PERSONAL_USER_ID {
        let legacy = server_global_skills_dir(data_dir);
        if legacy != owner_dir {
            out.push((legacy, "global"));
        }
    }
    if let Some(root) = project_path {
        let root_path = Path::new(root);
        let root_real = resolve_realpath_lossy(root_path);
        for subdir in PROJECT_SKILL_SUBDIRS {
            let dir = root_path.join(subdir);
            let dir_real = resolve_realpath_lossy(&dir);
            if dir_real.starts_with(&root_real) {
                out.push((dir, "project"));
            }
        }
    }
    out
}

fn norm_skill_id_for_vault(skill_id: &str) -> String {
    let lower = skill_id.trim().to_ascii_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '.' | '-') {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches(|c| matches!(c, '-' | '.' | '_'))
        .to_owned()
}

fn vault_read_prefixes(skill_id: &str, owner_user_id: i64) -> Vec<String> {
    let norm = norm_skill_id_for_vault(skill_id);
    let primary = format!("skill.u{owner_user_id}.{norm}.");
    if owner_user_id == PERSONAL_USER_ID {
        vec![primary, format!("skill.{norm}.")]
    } else {
        vec![primary]
    }
}

fn vault_store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config").join("credentials_vault.json")
}

fn vault_key_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config").join(".credentials_vault.key")
}

#[derive(Clone)]
struct VaultMeta {
    name: String,
    hint: String,
    has_ct: bool,
}

fn read_vault_entries(data_dir: &Path) -> Vec<VaultMeta> {
    let path = vault_store_path(data_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(entries) = doc.get("entries").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names: Vec<&String> = entries.keys().collect();
    names.sort();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let row = entries.get(name).and_then(Value::as_object);
        let hint = row
            .and_then(|r| r.get("hint"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("****")
            .to_owned();
        let has_ct = row
            .and_then(|r| r.get("ct"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        out.push(VaultMeta {
            name: name.clone(),
            hint,
            has_ct,
        });
    }
    out
}

fn vault_env_map(
    data_dir: &Path,
    skill_id: &str,
    owner_user_id: i64,
) -> BTreeMap<String, VaultMeta> {
    let entries = read_vault_entries(data_dir);
    let prefixes = vault_read_prefixes(skill_id, owner_user_id);
    let mut out = BTreeMap::new();
    // Legacy first, owner-specific last so owner wins.
    for prefix in prefixes.iter().rev() {
        for meta in &entries {
            if let Some(suffix) = meta.name.strip_prefix(prefix.as_str()) {
                out.insert(suffix.to_ascii_uppercase(), meta.clone());
            }
        }
    }
    out
}

fn vault_has_env(data_dir: &Path, skill_id: &str, env_var: &str, owner_user_id: i64) -> bool {
    if !vault_key_path(data_dir).is_file() {
        return false;
    }
    let suffix = env_var.trim().to_ascii_lowercase();
    if suffix.is_empty() {
        return false;
    }
    let entries = read_vault_entries(data_dir);
    for prefix in vault_read_prefixes(skill_id, owner_user_id) {
        let full = format!("{prefix}{suffix}");
        if entries.iter().any(|e| e.name == full && e.has_ct) {
            return true;
        }
    }
    false
}

fn is_valid_vault_entry_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
}

fn delete_vault_entries_for_names(data_dir: &Path, target_names: &[String]) -> Result<usize, ()> {
    let valid: HashSet<String> = target_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_vault_entry_name(s))
        .collect();
    if valid.is_empty() {
        return Ok(0);
    }
    let store_path = vault_store_path(data_dir);
    if !store_path.exists() {
        return Ok(0);
    }
    let removed = update_json_file_atomic(
        &store_path,
        json!({"version": 1, "entries": {}}),
        false,
        |current| -> Result<(Option<Value>, usize), ()> {
            let mut doc = match current {
                Value::Null => {
                    let mut m = Map::new();
                    m.insert("version".to_owned(), json!(1));
                    m.insert("entries".to_owned(), Value::Object(Map::new()));
                    m
                }
                Value::Object(m) => m,
                _ => return Err(()),
            };
            let Some(entries) = doc.get_mut("entries").and_then(Value::as_object_mut) else {
                return Err(());
            };
            let mut count = 0usize;
            for name in &valid {
                if entries.remove(name).is_some() {
                    count += 1;
                }
            }
            if count > 0 {
                Ok((Some(Value::Object(doc)), count))
            } else {
                Ok((None, 0))
            }
        },
    )
    .map_err(|_| ())?;
    #[cfg(unix)]
    if removed > 0 {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600));
    }
    Ok(removed)
}

fn clear_skill_vault_env(data_dir: &Path, skill_id: &str, owner_user_id: i64) {
    let prefixes = vault_read_prefixes(skill_id, owner_user_id);
    let to_remove: Vec<String> = read_vault_entries(data_dir)
        .into_iter()
        .filter(|m| prefixes.iter().any(|p| m.name.starts_with(p.as_str())))
        .map(|m| m.name)
        .collect();
    let _ = delete_vault_entries_for_names(data_dir, &to_remove);
}

enum SkillReadOutcome {
    Ok(Map<String, Value>),
    Skip,
}

fn read_package_sidecars(package_dir: &Path) -> (String, Option<Map<String, Value>>) {
    let mut catalog_id = String::new();
    let marker = package_dir.join(".catalog_id");
    if marker.is_file() {
        if let Ok(raw) = fs::read_to_string(&marker) {
            let trimmed = raw.trim();
            if trimmed.chars().count() <= 128 {
                catalog_id = trimmed.to_owned();
            }
        }
    }
    let mut origin = None;
    let origin_path = package_dir.join(".skill-origin.json");
    if let Ok(meta) = fs::symlink_metadata(&origin_path) {
        if meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 4_096 {
            if let Ok(raw) = fs::read_to_string(&origin_path) {
                if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&raw) {
                    origin = Some(parsed);
                }
            }
        }
    }
    (catalog_id, origin)
}

fn read_skill_package_record(
    data_dir: &Path,
    skill_md: &Path,
    scope: &str,
    package_dir: &Path,
    skill_id: &str,
    owner_user_id: i64,
) -> SkillReadOutcome {
    read_skill_package_record_with_metadata(
        data_dir,
        skill_md,
        scope,
        package_dir,
        skill_id,
        owner_user_id,
        SkillMetadataRead::Standard,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillMetadataRead {
    Standard,
    MemoryToggle,
}

fn read_skill_package_record_with_metadata(
    data_dir: &Path,
    skill_md: &Path,
    scope: &str,
    package_dir: &Path,
    skill_id: &str,
    owner_user_id: i64,
    metadata: SkillMetadataRead,
) -> SkillReadOutcome {
    let Ok(link_meta) = fs::symlink_metadata(skill_md) else {
        return SkillReadOutcome::Skip;
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return SkillReadOutcome::Skip;
    }
    let Ok(text) = fs::read_to_string(skill_md) else {
        return SkillReadOutcome::Skip;
    };
    let parse_native = || {
        let (meta, body) = tofu_memory::frontmatter::parse_frontmatter(&text);
        (meta.into_iter().collect(), body)
    };
    let (mut meta, body) = match metadata {
        SkillMetadataRead::Standard => parse_frontmatter(&text).into_parts(),
        SkillMetadataRead::MemoryToggle => parse_native(),
    };

    // An explicit frontmatter policy takes precedence over the package sidecar.
    if !matches!(meta.get("allow_implicit_invocation"), Some(Value::Bool(_))) {
        let agents = package_dir.join("agents");
        let sidecar = agents.join("openai.yaml");
        if fs::symlink_metadata(&agents).is_ok_and(|entry| entry.is_dir())
            && fs::symlink_metadata(&sidecar).is_ok_and(|entry| entry.is_file())
        {
            let Ok(file) = fs::File::open(&sidecar) else {
                return SkillReadOutcome::Skip;
            };
            let mut raw = String::new();
            if file
                .take(SKILL_MD_MAX_BYTES + 1)
                .read_to_string(&mut raw)
                .is_err()
                || raw.len() as u64 > SKILL_MD_MAX_BYTES
            {
                return SkillReadOutcome::Skip;
            }
            if let Some(policy) = tofu_memory::frontmatter::parse_openai_yaml_policy(&raw) {
                meta.insert("allow_implicit_invocation".to_owned(), Value::Bool(policy));
            }
        }
    }

    let default_name = py_title_case(&skill_id.replace(['_', '-'], " "));
    let name = match meta.get("name") {
        Some(v) if !value_as_py_str(Some(v)).is_empty() => value_as_py_str(Some(v)),
        _ => default_name,
    };

    let md_block = meta
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|md| {
            md.get("openclaw")
                .or_else(|| md.get("clawdbot"))
                .and_then(Value::as_object)
        });
    let requires = md_block
        .and_then(|b| b.get("requires"))
        .and_then(Value::as_object);
    let pkg_bins = coerce_str_list(requires.and_then(|r| r.get("bins")));
    let pkg_any_bins = coerce_str_list(requires.and_then(|r| r.get("anyBins")));
    let pkg_env = coerce_str_list(requires.and_then(|r| r.get("env")));
    let pkg_tools = coerce_str_list(requires.and_then(|r| r.get("tools")));
    let pkg_os = coerce_str_list(md_block.and_then(|b| b.get("os")));
    let pkg_homepage = md_block
        .and_then(|b| b.get("homepage"))
        .or_else(|| meta.get("homepage"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_always = md_block
        .and_then(|b| b.get("always"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pkg_primary_env = md_block
        .and_then(|b| b.get("primaryEnv"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_install_specs = md_block
        .and_then(|b| b.get("install"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let legacy_bins = coerce_str_list(meta.get("requires_bins"));
    let legacy_env = coerce_str_list(meta.get("requires_env"));
    let legacy_tools = coerce_str_list(meta.get("requires_tools"));

    let requires_bins = if !legacy_bins.is_empty() {
        legacy_bins
    } else {
        pkg_bins
    };
    let requires_env = if !legacy_env.is_empty() {
        legacy_env
    } else {
        pkg_env
    };
    let requires_tools = if !legacy_tools.is_empty() {
        legacy_tools
    } else {
        pkg_tools
    };

    let allow_implicit = meta
        .get("allow_implicit_invocation")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled = meta.get("enabled").cloned().unwrap_or(Value::Bool(true));

    // Eligibility check (env checks process env OR owner vault).
    let mut reasons: Vec<String> = Vec::new();
    if !pkg_always {
        for bin in &requires_bins {
            if !which_binary(bin) {
                reasons.push(format!("binary `{bin}` not found on PATH"));
            }
        }
        if !pkg_any_bins.is_empty() && !pkg_any_bins.iter().any(|bin| which_binary(bin)) {
            reasons.push(format!(
                "none of `{}` found on PATH",
                pkg_any_bins.join("`/`")
            ));
        }
        for var in &requires_env {
            let present = std::env::var(var).is_ok_and(|v| !v.is_empty())
                || vault_has_env(data_dir, skill_id, var, owner_user_id);
            if !present {
                reasons.push(format!("env var `{var}` not set"));
            }
        }
        if !pkg_os.is_empty() {
            let cur_os = std::env::consts::OS;
            let py_os = if cur_os == "macos" {
                "darwin"
            } else if cur_os == "windows" {
                "win32"
            } else {
                cur_os
            };
            if !pkg_os.iter().any(|o| o == py_os) {
                reasons.push(format!(
                    "requires OS {} (current: {py_os})",
                    pkg_os.join("/")
                ));
            }
        }
    }
    let eligible = reasons.is_empty();

    let (catalog_id, origin) = read_package_sidecars(package_dir);
    let origin_str = |key: &str, limit: usize| -> String {
        origin
            .as_ref()
            .and_then(|o| o.get(key))
            .map(|v| value_as_py_str(Some(v)))
            .unwrap_or_default()
            .chars()
            .take(limit)
            .collect()
    };

    let mut record = Map::new();
    record.insert("id".to_owned(), Value::String(skill_id.to_owned()));
    record.insert("name".to_owned(), Value::String(name));
    record.insert(
        "description".to_owned(),
        Value::String(value_as_py_str(meta.get("description"))),
    );
    record.insert(
        "trigger".to_owned(),
        Value::String(value_as_py_str(meta.get("trigger"))),
    );
    record.insert("enabled".to_owned(), enabled);
    record.insert(
        "tags".to_owned(),
        Value::Array(
            coerce_str_list(meta.get("tags"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    record.insert(
        "requires_bins".to_owned(),
        Value::Array(requires_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_any_bins".to_owned(),
        Value::Array(pkg_any_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_env".to_owned(),
        Value::Array(requires_env.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_tools".to_owned(),
        Value::Array(requires_tools.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_os".to_owned(),
        Value::Array(pkg_os.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "allow_implicit_invocation".to_owned(),
        Value::Bool(allow_implicit),
    );
    record.insert("always".to_owned(), Value::Bool(pkg_always));
    record.insert("homepage".to_owned(), Value::String(pkg_homepage));
    record.insert("primary_env".to_owned(), Value::String(pkg_primary_env));
    record.insert("install_specs".to_owned(), Value::Array(pkg_install_specs));
    record.insert(
        "created".to_owned(),
        meta.get("created")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert(
        "updated".to_owned(),
        meta.get("updated")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert("scope".to_owned(), Value::String(scope.to_owned()));
    record.insert("body".to_owned(), Value::String(body.trim().to_owned()));
    record.insert(
        "filepath".to_owned(),
        Value::String(skill_md.to_string_lossy().into_owned()),
    );
    record.insert("is_package".to_owned(), Value::Bool(true));
    record.insert(
        "package_dir".to_owned(),
        Value::String(package_dir.to_string_lossy().into_owned()),
    );
    record.insert("catalog_id".to_owned(), Value::String(catalog_id));
    record.insert(
        "source_revision".to_owned(),
        Value::String(origin_str("source_revision", 128)),
    );
    record.insert(
        "source_registry".to_owned(),
        Value::String(origin_str("source_registry", 64)),
    );
    record.insert(
        "source_url".to_owned(),
        Value::String(origin_str("source_url", 2_048)),
    );
    record.insert(
        "content_sha256".to_owned(),
        Value::String(origin_str("content_sha256", 64)),
    );
    record.insert("status".to_owned(), Value::String("active".to_owned()));
    record.insert("status_reason".to_owned(), Value::String(String::new()));
    record.insert("superseded_by".to_owned(), Value::Object(Map::new()));
    record.insert("provenance".to_owned(), Value::Object(Map::new()));
    record.insert("sensitive".to_owned(), Value::Bool(false));
    record.insert("recurrences".to_owned(), Value::Object(Map::new()));
    record.insert("eligible".to_owned(), Value::Bool(eligible));
    record.insert(
        "ineligible_reasons".to_owned(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    SkillReadOutcome::Ok(record)
}

fn scan_skills(
    data_dir: &Path,
    project_path: Option<&str>,
    owner_user_id: i64,
    include_shadowed: bool,
) -> Option<Vec<Map<String, Value>>> {
    if let Some(proj) = project_path {
        run_storage_migrations(data_dir, Path::new(proj));
    } else {
        let _ = tofu_memory::storage::migrate_server_store_packages(
            &data_dir.join("memories").join("global"),
            &data_dir.join("skills").join("global"),
        );
    }

    let dirs = skill_scan_dirs(data_dir, project_path, owner_user_id);
    let mut skills: Vec<Map<String, Value>> = Vec::new();
    let mut winner_indices: HashMap<String, usize> = HashMap::new();

    for (directory, scope) in dirs {
        if !directory.is_dir() {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&directory) else {
            continue;
        };
        let mut packages: Vec<(String, PathBuf, PathBuf)> = Vec::new();
        let mut scanned = 0usize;
        for entry in read_dir.flatten() {
            scanned += 1;
            if scanned > SKILL_ROOT_MAX_SCANNED_ENTRIES {
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if scope == "project" && name == "global" {
                continue;
            }
            let pkg_dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&pkg_dir) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let skill_md = pkg_dir.join("SKILL.md");
            let Ok(md_meta) = fs::symlink_metadata(&skill_md) else {
                continue;
            };
            if md_meta.file_type().is_symlink() || !md_meta.is_file() {
                continue;
            }
            packages.push((name, pkg_dir, skill_md));
            if packages.len() >= SKILL_ROOT_MAX_PACKAGES {
                break;
            }
        }
        packages.sort_by(|a, b| a.0.cmp(&b.0));

        for (skill_id, pkg_dir, skill_md) in packages {
            let mut rec = match read_skill_package_record(
                data_dir,
                &skill_md,
                scope,
                &pkg_dir,
                &skill_id,
                owner_user_id,
            ) {
                SkillReadOutcome::Ok(r) => r,
                SkillReadOutcome::Skip => continue,
            };
            let real_pkg = resolve_realpath_lossy(&pkg_dir);
            let skill_ref = sha256_hex(real_pkg.to_string_lossy().as_bytes());
            rec.insert("skill_ref".to_owned(), Value::String(skill_ref));
            if let Some(&winner_idx) = winner_indices.get(&skill_id) {
                let prev = skills[winner_idx]
                    .get("shadowed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                skills[winner_idx].insert("shadowed".to_owned(), json!(prev + 1));
                if !include_shadowed {
                    continue;
                }
                let winner_ref = skills[winner_idx]
                    .get("skill_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                rec.insert("shadowed_by".to_owned(), Value::String(winner_ref));
            } else {
                winner_indices.insert(skill_id, skills.len());
            }
            skills.push(rec);
        }
    }
    Some(skills)
}

fn find_skill(
    data_dir: &Path,
    skill_id: &str,
    project_path: Option<&str>,
    skill_ref: Option<&str>,
    owner_user_id: i64,
) -> Option<Option<Map<String, Value>>> {
    let rows = scan_skills(data_dir, project_path, owner_user_id, skill_ref.is_some())?;
    let found = rows.into_iter().find(|s| {
        s.get("id").and_then(Value::as_str) == Some(skill_id)
            && match skill_ref {
                Some(r) => s.get("skill_ref").and_then(Value::as_str) == Some(r),
                None => true,
            }
    });
    Some(found)
}

fn classify_file_kind(relpath: &str) -> &'static str {
    let base = Path::new(relpath)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(relpath);
    if base == "SKILL.md" {
        return "skill";
    }
    let ext = Path::new(base)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if SCRIPT_EXTS.contains(&ext.as_str()) {
        "script"
    } else if DOC_EXTS.contains(&ext.as_str()) {
        "doc"
    } else if CONFIG_EXTS.contains(&ext.as_str()) {
        "config"
    } else {
        "asset"
    }
}

fn list_skill_files(package_dir: &Path) -> Vec<Value> {
    let Ok(root_meta) = fs::symlink_metadata(package_dir) else {
        return Vec::new();
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Vec::new();
    }
    let mut out: Vec<(String, u64, &'static str)> = Vec::new();
    let mut pending: Vec<(String, PathBuf)> = vec![(String::new(), package_dir.to_path_buf())];
    let mut dir_count = 0usize;
    let mut scanned = 0usize;
    let mut exhausted = false;

    while let Some((rel_dir, directory)) = pending.pop() {
        if out.len() >= MANIFEST_MAX_FILES || exhausted {
            break;
        }
        let Ok(read_dir) = fs::read_dir(&directory) else {
            continue;
        };
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir.flatten() {
            scanned += 1;
            if scanned > MANIFEST_MAX_SCANNED_ENTRIES {
                exhausted = true;
                break;
            }
            if let Ok(name) = entry.file_name().into_string() {
                entries.push((name, entry.path()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut child_dirs: Vec<(String, PathBuf)> = Vec::new();
        for (name, path) in entries {
            if name.starts_with('.') {
                continue;
            }
            let relative = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if dir_count >= MANIFEST_MAX_DIRECTORIES {
                    exhausted = true;
                    break;
                }
                dir_count += 1;
                child_dirs.push((relative, path));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let kind = classify_file_kind(&relative);
            out.push((relative, meta.len(), kind));
            if out.len() >= MANIFEST_MAX_FILES {
                break;
            }
        }
        if !exhausted {
            for child in child_dirs.into_iter().rev() {
                pending.push(child);
            }
        }
    }
    out.sort_by(|a, b| (a.2 != "skill").cmp(&(b.2 != "skill")).then(a.0.cmp(&b.0)));
    out.into_iter()
        .map(|(path, size, kind)| json!({"path": path, "size": size, "kind": kind}))
        .collect()
}

fn py_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn write_text_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let suffix = crate::routes::random_hex(8).unwrap_or_else(|_| "0".to_owned());
    let tmp = parent.join(format!(
        ".{}.tmp.{suffix}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("skill"),
    ));
    fs::write(&tmp, content.as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(super) enum SkillToggleError {
    NotFound,
    Unavailable,
    Io(std::io::Error),
}

fn check_skill_instruction_file(filepath: &Path) -> Result<(), SkillToggleError> {
    let meta = fs::symlink_metadata(filepath).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SkillToggleError::NotFound
        } else {
            SkillToggleError::Io(error)
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(SkillToggleError::NotFound);
    }
    if meta.len() > SKILL_MD_MAX_BYTES {
        return Err(SkillToggleError::Unavailable);
    }
    Ok(())
}

pub(super) fn toggle_memory_skill_package(
    data_dir: &Path,
    project_path: &Path,
    package_dir: &Path,
    scope: &str,
    skill_id: &str,
    owner_user_id: i64,
    requested_enabled: Option<bool>,
) -> Result<Value, SkillToggleError> {
    let meta = fs::symlink_metadata(package_dir).map_err(|_| SkillToggleError::NotFound)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SkillToggleError::NotFound);
    }
    let package_dir = fs::canonicalize(package_dir).map_err(|_| SkillToggleError::NotFound)?;
    let visible = if scope == "global" {
        let root = fs::canonicalize(data_dir).map_err(|_| SkillToggleError::NotFound)?;
        package_dir == owner_global_skills_dir(&root, owner_user_id).join(skill_id)
            || (owner_user_id == PERSONAL_USER_ID
                && package_dir == server_global_skills_dir(&root).join(skill_id))
    } else {
        let root = fs::canonicalize(project_path).map_err(|_| SkillToggleError::NotFound)?;
        let skill_root = fs::canonicalize(root.join(".tofu").join("skills"))
            .map_err(|_| SkillToggleError::NotFound)?;
        skill_root.starts_with(&root) && package_dir == skill_root.join(skill_id)
    };
    if !visible {
        return Err(SkillToggleError::NotFound);
    }
    let filepath = package_dir.join("SKILL.md");
    check_skill_instruction_file(&filepath)?;
    let SkillReadOutcome::Ok(skill) = read_skill_package_record_with_metadata(
        data_dir,
        &filepath,
        scope,
        &package_dir,
        skill_id,
        owner_user_id,
        SkillMetadataRead::MemoryToggle,
    ) else {
        return Err(SkillToggleError::Unavailable);
    };
    toggle_skill_record(
        data_dir,
        &skill,
        owner_user_id,
        requested_enabled,
        SkillMetadataRead::MemoryToggle,
    )
}

fn toggle_skill_record(
    data_dir: &Path,
    skill: &Map<String, Value>,
    owner_user_id: i64,
    requested_enabled: Option<bool>,
    metadata: SkillMetadataRead,
) -> Result<Value, SkillToggleError> {
    let current_enabled = skill.get("enabled").map(py_truthy).unwrap_or(true);
    let next_enabled = requested_enabled.unwrap_or(!current_enabled);
    let filepath_str = skill.get("filepath").and_then(Value::as_str).unwrap_or("");
    let pkg_dir_str = skill
        .get("package_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let scope = skill
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project");
    let filepath = Path::new(filepath_str);
    check_skill_instruction_file(filepath)?;
    let text = fs::read_to_string(filepath).map_err(SkillToggleError::Io)?;
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    if lines.is_empty() && !text.is_empty() {
        lines.push(text.clone());
    }
    if lines.is_empty() || lines[0].trim() != "---" {
        return Err(SkillToggleError::Unavailable);
    }
    let closing = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim() == "---" && !line.starts_with(' ') && !line.starts_with('\t'))
        .map(|(i, _)| i);
    let Some(closing_idx) = closing else {
        return Err(SkillToggleError::Unavailable);
    };
    let enabled_lines: Vec<usize> = lines[1..closing_idx]
        .iter()
        .enumerate()
        .filter_map(|(offset, line)| {
            if !line.starts_with(' ')
                && !line.starts_with('\t')
                && line.split_once(':').map(|(k, _)| k.trim()) == Some("enabled")
            {
                Some(offset + 1)
            } else {
                None
            }
        })
        .collect();
    if enabled_lines.len() > 1 {
        return Err(SkillToggleError::Unavailable);
    }
    let newline = if lines[0].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let rendered = format!(
        "enabled: {}{newline}",
        if next_enabled { "true" } else { "false" }
    );
    if let Some(&idx) = enabled_lines.first() {
        lines[idx] = rendered;
    } else {
        lines.insert(closing_idx, rendered);
    }
    let rendered_text = lines.concat();
    if rendered_text != text {
        write_text_atomic(filepath, &rendered_text).map_err(SkillToggleError::Io)?;
    }
    let SkillReadOutcome::Ok(mut updated) = read_skill_package_record_with_metadata(
        data_dir,
        filepath,
        scope,
        Path::new(pkg_dir_str),
        skill
            .get("id")
            .and_then(Value::as_str)
            .ok_or(SkillToggleError::Unavailable)?,
        owner_user_id,
        metadata,
    ) else {
        return Err(SkillToggleError::Unavailable);
    };
    updated.remove("filepath");
    updated.remove("package_dir");
    Ok(sort_json_value(&Value::Object(updated)))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

// ── Route handlers ──────────────────────────────────────────────────────

async fn handle_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let scope_filter = query_param(query, "scope").unwrap_or_else(|| "all".to_owned());
    let include_shadowed = query_param(query, "include_shadowed").as_deref() == Some("1");
    let data_dir = routes.data_dir();
    let project_path_clone = project_path.clone();

    let Some(payload) = tokio::task::spawn_blocking(move || {
        let rows = scan_skills(
            &data_dir,
            project_path_clone.as_deref(),
            owner_user_id,
            include_shadowed,
        )?;
        let mut out_skills: Vec<Value> = Vec::new();
        for mut row in rows {
            let pkg_dir = row
                .remove("package_dir")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            row.insert("source_path".to_owned(), Value::String(pkg_dir));
            row.remove("filepath");
            row.remove("body");
            let row_scope = row
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            row.insert(
                "project_path".to_owned(),
                if row_scope == "project" {
                    project_path_clone
                        .as_deref()
                        .map(|p| Value::String(p.to_owned()))
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
            if scope_filter == "all" || row_scope == scope_filter {
                out_skills.push(sort_json_value(&Value::Object(row)));
            }
        }
        let global_dest = owner_global_skills_dir(&data_dir, owner_user_id)
            .to_string_lossy()
            .into_owned();
        let project_dest = project_path_clone
            .as_deref()
            .map(|p| {
                Path::new(p)
                    .join(".tofu")
                    .join("skills")
                    .to_string_lossy()
                    .into_owned()
            })
            .map(Value::String)
            .unwrap_or(Value::Null);
        Some(json!({
            "skills": out_skills,
            "destinations": {
                "global": global_dest,
                "project": project_dest,
            }
        }))
    })
    .await
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to list skill packages",
            path,
            request_id,
        ));
    };

    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

async fn handle_catalog(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let data_dir = routes.data_dir();

    let Some(payload) = tokio::task::spawn_blocking(move || {
        let packages = scan_skills(&data_dir, project_path.as_deref(), owner_user_id, false)?;
        let mut installed_ids: BTreeSet<String> = BTreeSet::new();
        let mut by_catalog_id: HashMap<String, String> = HashMap::new();
        for pkg in &packages {
            let Some(id) = pkg.get("id").and_then(Value::as_str) else {
                continue;
            };
            installed_ids.insert(id.to_owned());
            if let Some(cid) = pkg.get("catalog_id").and_then(Value::as_str) {
                if !cid.is_empty() {
                    by_catalog_id.insert(cid.to_owned(), id.to_owned());
                }
            }
        }
        let mut catalog = sealed_catalog();
        for entry in &mut catalog {
            let Some(obj) = entry.as_object_mut() else {
                continue;
            };
            let cid = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mem_id = by_catalog_id
                .get(&cid)
                .cloned()
                .or_else(|| installed_ids.contains(&cid).then(|| cid.clone()));
            obj.insert("installed".to_owned(), Value::Bool(mem_id.is_some()));
            obj.insert(
                "installed_memory_id".to_owned(),
                Value::String(mem_id.unwrap_or_default()),
            );
        }
        let sorted_ids: Vec<Value> = installed_ids.into_iter().map(Value::String).collect();
        Some(json!({
            "catalog": catalog,
            "installed_ids": sorted_ids,
        }))
    })
    .await
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to load skill catalog",
            path,
            request_id,
        ));
    };

    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_files(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        NotFound(&'static str),
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        let Some(skill) = found else {
            return Outcome::NotFound("Skill package not found");
        };
        let pkg_dir = skill
            .get("package_dir")
            .and_then(Value::as_str)
            .unwrap_or("");
        let root = Path::new(pkg_dir);
        if !root.is_dir() {
            return Outcome::NotFound("Package directory missing");
        }
        let files = list_skill_files(root);
        let count = files.len();
        Outcome::Ok(json!({
            "skill_id": sid,
            "root": format!("skill://{sid}/"),
            "files": files,
            "count": count,
        }))
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to list skill files",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Ok(data) => Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        )),
        Outcome::NotFound(msg) => Some(v4_not_found(method, msg, path, request_id)),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_env_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        let Some(skill) = found else {
            return Outcome::NotFound;
        };
        let mut declared: Vec<String> = Vec::new();
        for name in coerce_str_list(skill.get("requires_env")) {
            let trimmed = name.trim().to_owned();
            if !trimmed.is_empty() && !declared.contains(&trimmed) {
                declared.push(trimmed);
            }
        }
        let primary = skill
            .get("primary_env")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !primary.is_empty() && !declared.contains(&primary) {
            declared.push(primary);
        }
        let configured = vault_env_map(&data_dir, &sid, owner_user_id);
        let mut rows: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for name in declared {
            let upper = name.to_ascii_uppercase();
            let meta = configured.get(&upper);
            rows.push(json!({
                "name": name,
                "declared": true,
                "configured": meta.is_some(),
                "hint": meta.map(|m| m.hint.as_str()).unwrap_or(""),
            }));
            seen.insert(upper);
        }
        for (upper, meta) in configured {
            if seen.contains(&upper) {
                continue;
            }
            rows.push(json!({
                "name": upper,
                "declared": false,
                "configured": true,
                "hint": meta.hint,
            }));
        }
        Outcome::Ok(json!({
            "skill_id": sid,
            "env": rows,
        }))
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to read skill environment",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Ok(data) => Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        )),
        Outcome::NotFound => Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        )),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_env_put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid_check = skill_id.to_owned();
    let Some(skill_found) = tokio::task::spawn_blocking(move || {
        find_skill(
            &data_dir,
            &sid_check,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        )
    })
    .await
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to locate skill package",
            path,
            request_id,
        ));
    };
    if skill_found.is_none() {
        return Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        ));
    }

    let parsed = match parse_json_body(body, headers, false, false, Some(&["name", "value"])) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let env_name = match parsed.get("name").and_then(Value::as_str).map(str::trim) {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => return Some(v4_bad_request(method, "name is required", path, request_id)),
    };
    let valid_env_name = {
        let b = env_name.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    };
    if !valid_env_name {
        return Some(v4_bad_request(
            method,
            &format!("'{env_name}' is not a valid env var name"),
            path,
            request_id,
        ));
    }
    let env_value = match parsed.get("value").and_then(Value::as_str).map(str::trim) {
        Some(v) if !v.is_empty() => v.to_owned(),
        _ => {
            return Some(v4_bad_request(
                method,
                "value is required",
                path,
                request_id,
            ))
        }
    };
    if env_value.len() > crate::routes::fernet::MAX_VAULT_VALUE_BYTES {
        return Some(v4_bad_request(
            method,
            &format!(
                "value exceeds {} bytes",
                crate::routes::fernet::MAX_VAULT_VALUE_BYTES
            ),
            path,
            request_id,
        ));
    }
    let config_dir = routes.config_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        BadRequest(String),
        Internal(String),
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let norm_sid = norm_skill_id_for_vault(&sid);
        let entry_name = format!(
            "skill.u{owner_user_id}.{norm_sid}.{}",
            env_name.to_ascii_lowercase()
        );
        let note = format!("skill {sid} env {}", env_name.to_ascii_uppercase());
        match crate::routes::fernet::vault_set_entry(
            &config_dir,
            &entry_name,
            &env_value,
            Some(&note),
        ) {
            Ok(mut meta) => {
                if let Some(obj) = meta.as_object_mut() {
                    obj.insert(
                        "name".to_owned(),
                        Value::String(env_name.to_ascii_uppercase()),
                    );
                }
                Outcome::Ok(meta)
            }
            Err(crate::routes::fernet::VaultError::BadInput(msg, _)) => Outcome::BadRequest(msg),
            Err(crate::routes::fernet::VaultError::Internal(msg)) => Outcome::Internal(msg),
        }
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to update skill environment",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Ok(binding) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "binding": binding }),
            request_id,
        )),
        Outcome::BadRequest(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
        Outcome::Internal(msg) => Some(crate::routes::v4_internal_error(
            method, &msg, path, request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_env_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    env_name: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();
    let ename = env_name.to_owned();

    enum Outcome {
        Deleted,
        SkillNotFound,
        BindingNotFound,
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        if found.is_none() {
            return Outcome::SkillNotFound;
        }
        let suffix = ename.trim().to_ascii_lowercase();
        let targets: Vec<String> = vault_read_prefixes(&sid, owner_user_id)
            .into_iter()
            .map(|p| format!("{p}{suffix}"))
            .collect();
        match delete_vault_entries_for_names(&data_dir, &targets) {
            Ok(n) if n > 0 => Outcome::Deleted,
            Ok(_) => Outcome::BindingNotFound,
            Err(()) => Outcome::Fallback,
        }
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to delete skill environment binding",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Deleted => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"name": env_name}),
            request_id,
        )),
        Outcome::SkillNotFound => Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        )),
        Outcome::BindingNotFound => Some(v4_not_found(
            method,
            &format!("No binding for {env_name}"),
            path,
            request_id,
        )),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_toggle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["enabled"])) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let requested_enabled = parsed
        .get("enabled")
        .filter(|v| !v.is_null())
        .map(py_truthy);
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        let Some(skill) = found else {
            return Outcome::NotFound;
        };
        match toggle_skill_record(
            &data_dir,
            &skill,
            owner_user_id,
            requested_enabled,
            SkillMetadataRead::Standard,
        ) {
            Ok(updated) => Outcome::Ok(updated),
            Err(_) => Outcome::Fallback,
        }
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to toggle skill package",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Ok(mem) => Some(v4_json_response(method, StatusCode::OK, &mem, request_id)),
        Outcome::NotFound => Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        )),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Deleted,
        NotFound,
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        let Some(skill) = found else {
            return Outcome::NotFound;
        };
        let pkg = skill
            .get("package_dir")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pkg_path = Path::new(pkg);
        if pkg.is_empty() || !pkg_path.is_dir() {
            return Outcome::NotFound;
        }
        let allowed: Vec<PathBuf> =
            skill_scan_dirs(&data_dir, project_path.as_deref(), owner_user_id)
                .into_iter()
                .map(|(d, _)| resolve_realpath_lossy(&d))
                .collect();
        let pkg_real = resolve_realpath_lossy(pkg_path);
        if !allowed.iter().any(|a| pkg_real.starts_with(a)) {
            return Outcome::NotFound;
        }
        if fs::remove_dir_all(pkg_path).is_err() {
            return Outcome::Fallback;
        }
        clear_skill_vault_env(&data_dir, &sid, owner_user_id);
        Outcome::Deleted
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to delete skill package",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Deleted => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"deleted": true}),
            request_id,
        )),
        Outcome::NotFound => Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        )),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_scope(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    skill_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["scope", "target_project_path"]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let scope = parsed
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if scope != "project" && scope != "global" {
        return Some(v4_bad_request(
            method,
            &format!("Invalid scope: {scope}"),
            path,
            request_id,
        ));
    }
    let target_project_path = if scope == "project" {
        match parsed.get("target_project_path").and_then(Value::as_str) {
            Some(target) if Path::new(target).is_absolute() && Path::new(target).is_dir() => {
                Some(target.to_owned())
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Select an existing absolute project directory",
                    path,
                    request_id,
                ));
            }
        }
    } else {
        None
    };

    let project_path = decode_proxy_path_arg(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        BadRequest(String),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = tokio::task::spawn_blocking(move || {
        let Some(found) = find_skill(
            &data_dir,
            &sid,
            project_path.as_deref(),
            skill_ref.as_deref(),
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        let Some(mut skill) = found else {
            return Outcome::NotFound;
        };
        let src_str = skill
            .get("package_dir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let src = Path::new(&src_str);
        if src_str.is_empty() || !src.is_dir() {
            return Outcome::Fallback;
        }
        let dst_root = if scope == "global" {
            owner_global_skills_dir(&data_dir, owner_user_id)
        } else {
            let target_proj = target_project_path
                .as_deref()
                .or(project_path.as_deref())
                .unwrap_or("");
            let root_path = Path::new(target_proj).join(".tofu").join("skills");
            let proj_real = resolve_realpath_lossy(Path::new(target_proj));
            let dst_real = resolve_realpath_lossy(&root_path);
            if !dst_real.starts_with(&proj_real) {
                return Outcome::BadRequest(
                    "Skill destination escapes the selected project".to_owned(),
                );
            }
            root_path
        };
        if fs::create_dir_all(&dst_root).is_err() {
            return Outcome::Fallback;
        }
        let dst = dst_root.join(&sid);
        if resolve_realpath_lossy(src) == resolve_realpath_lossy(&dst) {
            skill.remove("filepath");
            skill.remove("package_dir");
            return Outcome::Ok(json!({"skill": sort_json_value(&Value::Object(skill))}));
        }
        if fs::symlink_metadata(&dst).is_ok() {
            return Outcome::BadRequest(format!("{sid} already exists in {scope} scope"));
        }
        if fs::rename(src, &dst).is_err()
            && (copy_dir_recursive(src, &dst).is_err() || fs::remove_dir_all(src).is_err())
        {
            let _ = fs::remove_dir_all(&dst);
            return Outcome::Fallback;
        }
        let SkillReadOutcome::Ok(mut updated) = read_skill_package_record(
            &data_dir,
            &dst.join("SKILL.md"),
            &scope,
            &dst,
            &sid,
            owner_user_id,
        ) else {
            return Outcome::Fallback;
        };
        updated.remove("filepath");
        updated.remove("package_dir");
        Outcome::Ok(json!({"skill": sort_json_value(&Value::Object(updated))}))
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to update skill package scope",
            path,
            request_id,
        ));
    };

    match outcome {
        Outcome::Ok(data) => Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
        Outcome::BadRequest(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
        Outcome::NotFound => Some(v4_not_found(
            method,
            "Skill package not found",
            path,
            request_id,
        )),
        Outcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_operation_unavailable",
            "Skill package state cannot be read in this build",
            path,
            request_id,
        )),
    }
}

const INSTALL_MAX_BYTES: usize = 25 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
async fn handle_install(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some((principal, owner)) = principal
        .and_then(|principal| require_owner_id(Some(principal)).map(|owner| (principal, owner)))
    else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if multipart_boundary(headers).is_none() {
        return Some(v4_bad_request(
            method,
            "Upload a zip as multipart/form-data; server paths are not accepted",
            path,
            request_id,
        ));
    }
    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => {
            return Some(v4_bad_request(method, "No file uploaded", path, request_id));
        }
    };
    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file uploaded", path, request_id));
    };
    if file_part.data.len() > INSTALL_MAX_BYTES {
        return Some(v4_payload_too_large(
            method,
            INSTALL_MAX_BYTES,
            path,
            request_id,
        ));
    }
    let scope = parts
        .iter()
        .find(|p| p.name == "scope")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "global".to_owned());
    if !matches!(scope.as_str(), "project" | "global") {
        return Some(v4_bad_request(
            method,
            &format!("Invalid scope: {scope}"),
            path,
            request_id,
        ));
    }
    if scope == "project" {
        let project_path = query_param(query, "project_path").unwrap_or_default();
        let p = Path::new(&project_path);
        if project_path.is_empty() || !p.is_absolute() {
            return Some(v4_bad_request(
                method,
                "Select an existing absolute project directory",
                path,
                request_id,
            ));
        }
    }
    if parse_zip_directory(&file_part.data, 4096, 25 * 1024 * 1024).is_err() {
        return Some(v4_bad_request(
            method,
            "Uploaded file is not a valid zip archive",
            path,
            request_id,
        ));
    }
    let overwrite = parts
        .iter()
        .find(|p| p.name == "overwrite")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if scope != "global" || overwrite {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "skill_install_requires_package_workflow",
            "Project installation and package replacement require their own installation workflow.",
            path,
            request_id,
        ));
    }
    let tenant = principal.tenant_id.as_deref();
    let owner_matches = if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        u64::try_from(owner).ok() == Some(bound_owner) && tenant.is_none()
    } else if let Some(bound_tenant) = routes.store.bound_tofudb_tenant() {
        tenant.is_none_or(|id| id == bound_tenant.to_string())
    } else {
        false
    };
    if !super::is_personal_deployment() || owner != PERSONAL_USER_ID || !owner_matches {
        return Some(v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "skill_install_owner_scope_required",
            "This upload requires the personal Home package owner.",
            path,
            request_id,
        ));
    }

    let unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "skill_install_unavailable",
            "The native package store could not install the archive.",
            path,
            request_id,
        )
    };
    #[cfg(target_os = "linux")]
    {
        let data_dir = routes.data_dir();
        let bytes = file_part.data.clone();
        Some(
            match tokio::task::spawn_blocking(move || install_zip::install(&data_dir, owner, bytes))
                .await
            {
                Ok(Ok(result)) => {
                    v4_json_response(method, StatusCode::CREATED, &result, request_id)
                }
                Ok(Err(install_zip::Error::Invalid(detail))) => {
                    v4_bad_request(method, &detail, path, request_id)
                }
                Ok(Err(install_zip::Error::Unavailable)) | Err(_) => unavailable(),
            },
        )
    }
    #[cfg(not(target_os = "linux"))]
    Some(unavailable())
}

fn handle_catalog_search(
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let q = query_param(query, "q")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if q.is_empty() {
        return Some(v4_bad_request(method, "q is required", path, request_id));
    }
    if q.chars().count() > 160 {
        return Some(v4_bad_request(
            method,
            "q exceeds 160 characters",
            path,
            request_id,
        ));
    }
    let limit_raw = query_param(query, "limit").unwrap_or_else(|| "8".to_owned());
    let limit_slice: String = limit_raw.chars().take(16).collect();
    let Ok(limit) = limit_slice.trim().parse::<i64>() else {
        return Some(v4_bad_request(
            method,
            "limit must be an integer",
            path,
            request_id,
        ));
    };
    if !(1..=8).contains(&limit) {
        return Some(v4_bad_request(
            method,
            "limit must be between 1 and 8",
            path,
            request_id,
        ));
    }
    Some(crate::routes::v4_native_route_unavailable(
        method,
        "Skill catalog search is not implemented in the native host.",
        path,
        request_id,
    ))
}

fn handle_catalog_install(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["overwrite", "scope", "skill_id", "source_revision"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let skill_id = value_as_py_str(parsed.get("skill_id")).trim().to_owned();
    if skill_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "skill_id is required",
            path,
            request_id,
        ));
    }
    let source_revision = value_as_py_str(parsed.get("source_revision"))
        .trim()
        .to_owned();
    if source_revision.chars().count() > 128 {
        return Some(v4_bad_request(
            method,
            "source_revision exceeds 128 characters",
            path,
            request_id,
        ));
    }
    let scope_raw = value_as_py_str(parsed.get("scope"))
        .trim()
        .to_ascii_lowercase();
    let scope = if scope_raw.is_empty() {
        "global".to_owned()
    } else {
        scope_raw
    };
    if !matches!(scope.as_str(), "project" | "global") {
        return Some(v4_bad_request(
            method,
            &format!("Invalid scope: {scope}"),
            path,
            request_id,
        ));
    }
    if scope == "project" {
        let project_path = query_param(query, "project_path").unwrap_or_default();
        let p = Path::new(&project_path);
        if project_path.is_empty() || !p.is_absolute() || !p.is_dir() {
            return Some(v4_bad_request(
                method,
                "Select an existing absolute project directory",
                path,
                request_id,
            ));
        }
    }
    if !skill_id.starts_with("clawhub:") {
        let in_catalog = sealed_catalog()
            .iter()
            .any(|e| e.get("id").and_then(Value::as_str) == Some(skill_id.as_str()));
        if !in_catalog {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "unknown_skill",
                &format!("Unknown catalog skill: {skill_id}"),
                path,
                request_id,
            ));
        }
    }
    Some(crate::routes::v4_native_route_unavailable(
        method,
        "Skill catalog installation is not implemented in the native host.",
        path,
        request_id,
    ))
}
