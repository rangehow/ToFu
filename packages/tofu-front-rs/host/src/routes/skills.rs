//! Native Rust handlers for the Skill-package API surface
//! (mirrors `packages/tofu-front-rs/host/src/routes`, `packages/tofu-knowledge-studio/src/skills`,
//! `packages/tofu-knowledge-studio/src/skills`, `packages/tofu-knowledge-studio/src/skills`, `packages/tofu-knowledge-studio/src/skills`,
//! `packages/tofu-knowledge-studio/src/skills`, and `packages/tofu-knowledge-studio/src/skills`):
//! - `GET` / `HEAD` `/api/v4/skills`
//! - `GET` / `HEAD` `/api/v4/skills/catalog`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/files`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/env`
//! - `DELETE` `/api/v4/skills/{skill_id}/env/{env_name}`
//! - `POST` `/api/v4/skills/{skill_id}/toggle`
//! - `DELETE` `/api/v4/skills/{skill_id}`
//! - `POST` `/api/v4/skills/{skill_id}/scope`
//!
//! - `GET` / `HEAD` `/api/v4/skills/catalog/search` (bounded ClawHub search + verification)
//! - `POST` `/api/v4/skills/catalog/install` (sealed catalog & ClawHub verified zip installer)
//! - `PUT` `/api/v4/skills/{skill_id}/env` (Fernet vault encryption)
//! - `POST` `/api/v4/skills/install` (multipart zip extraction + validator)
//! Installed packages use the native frontmatter and sidecar policy readers.

#[cfg(target_os = "linux")]
mod install_zip;

use crate::auth::AuthContext;
use crate::routes::http_client;
use crate::routes::memory::{
    coerce_str_list, memory_fs_mutex, parse_frontmatter, py_title_case, run_storage_migrations,
    value_as_py_str, which_binary,
};
use crate::routes::multipart::{multipart_boundary, parse_multipart, parse_zip_directory};
use crate::routes::{
    parse_json_body, percent_decode_segment, percent_encode_component, query_param,
    require_owner_id, sha256_hex, sort_json_value, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_not_found,
    v4_payload_too_large, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tofu_knowledge_studio::skills::installer;
use url::Url;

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
            handle_catalog_search(routes, method, path, query, headers, principal, request_id).await
        }
        SkillsRoute::CatalogInstall => {
            if *method != Method::POST {
                return None;
            }
            handle_catalog_install(
                routes, method, path, query, headers, body, principal, request_id,
            )
            .await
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

const CLAWHUB_BASE_URL: &str = "https://clawhub.ai";
const CLAWHUB_ALLOWED_HOSTS: &[&str] = &["clawhub.ai"];
const CODELOAD_ALLOWED_HOSTS: &[&str] = &["codeload.github.com"];
const CLAWHUB_SEARCH_TIMEOUT_SECS: u64 = 8;
const CLAWHUB_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;
const CATALOG_DOWNLOAD_TIMEOUT_SECS: u64 = 60;
const CATALOG_DOWNLOAD_MAX_BYTES: usize = 50 * 1024 * 1024;
const CLAWHUB_CACHE_TTL: Duration = Duration::from_secs(300);
const CLAWHUB_FAILURE_TTL: Duration = Duration::from_secs(30);
const CLAWHUB_SEARCH_CACHE_MAX: usize = 64;
const CLAWHUB_VERIFY_CACHE_MAX: usize = 256;
const CLAWHUB_FAILURE_CACHE_MAX: usize = 32;
const CLAWHUB_VERIFY_CONCURRENCY: usize = 4;
const CLAWHUB_MAX_MANIFEST_FILES: usize = 2_000;

struct BoundedTtlCache<K, V> {
    ttl: Duration,
    max_entries: usize,
    entries: Vec<(K, Instant, V)>,
}

impl<K: PartialEq, V: Clone> BoundedTtlCache<K, V> {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            entries: Vec::new(),
        }
    }

    fn get(&mut self, key: &K, now: Instant) -> Option<V> {
        let idx = self.entries.iter().position(|(k, _, _)| k == key)?;
        if now.duration_since(self.entries[idx].1) >= self.ttl {
            self.entries.remove(idx);
            return None;
        }
        let entry = self.entries.remove(idx);
        let value = entry.2.clone();
        self.entries.push(entry);
        Some(value)
    }

    fn insert(&mut self, key: K, value: V, now: Instant) {
        self.entries.retain(|(k, _, _)| k != &key);
        if self.entries.len() >= self.max_entries {
            let ttl = self.ttl;
            self.entries
                .retain(|(_, ts, _)| now.duration_since(*ts) < ttl);
        }
        while self.entries.len() >= self.max_entries {
            self.entries.remove(0);
        }
        self.entries.push((key, now, value));
    }
}

#[derive(Clone, Debug)]
struct ClawHubSearchHit {
    owner: String,
    slug: String,
    name: String,
    description: String,
    tags: Vec<String>,
    author: String,
    homepage: String,
    featured: bool,
    official: bool,
    downloads: i64,
    version: String,
}

#[derive(Clone, Debug)]
struct ClawHubVerifiedMeta {
    version: String,
    homepage: String,
    author: String,
    signed: bool,
}

#[derive(Clone, Debug)]
struct ClawHubFailure {
    code: String,
    detail: String,
    retry_after: Option<i64>,
    status: StatusCode,
}

impl ClawHubFailure {
    fn new(
        status: StatusCode,
        code: impl Into<String>,
        detail: impl Into<String>,
        retry_after: Option<i64>,
    ) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
            retry_after,
            status,
        }
    }
}

fn clawhub_search_cache() -> &'static Mutex<BoundedTtlCache<(String, usize), Vec<ClawHubSearchHit>>>
{
    static CACHE: OnceLock<Mutex<BoundedTtlCache<(String, usize), Vec<ClawHubSearchHit>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_CACHE_TTL,
            CLAWHUB_SEARCH_CACHE_MAX,
        ))
    })
}

fn clawhub_verify_cache(
) -> &'static Mutex<BoundedTtlCache<(String, String, String), ClawHubVerifiedMeta>> {
    static CACHE: OnceLock<Mutex<BoundedTtlCache<(String, String, String), ClawHubVerifiedMeta>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_CACHE_TTL,
            CLAWHUB_VERIFY_CACHE_MAX,
        ))
    })
}

fn clawhub_failure_cache() -> &'static Mutex<BoundedTtlCache<String, ClawHubFailure>> {
    static CACHE: OnceLock<Mutex<BoundedTtlCache<String, ClawHubFailure>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_FAILURE_TTL,
            CLAWHUB_FAILURE_CACHE_MAX,
        ))
    })
}

fn clawhub_owner_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,63}\z").expect("valid clawhub owner re"))
}

fn clawhub_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,95}\z").expect("valid clawhub slug re"))
}

fn clawhub_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[0-9A-Za-z][0-9A-Za-z._+-]{0,63}\z").expect("valid clawhub version re")
    })
}

fn hex_40_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9a-f]{40}\z").expect("valid hex 40 re"))
}

fn hex_64_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid hex 64 re"))
}

fn github_repo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}\z").expect("valid repo re")
    })
}

fn env_disables_online(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

fn online_catalog_enabled() -> bool {
    !env_disables_online(std::env::var("TOFU_SKILLS_ONLINE_CATALOG").ok().as_deref())
        && !env_disables_online(
            std::env::var("TOFU_SKILLS_ONLINE_DISCOVERY")
                .ok()
                .as_deref(),
        )
}

fn online_disabled_search_payload(query: &str) -> Value {
    json!({
        "catalog": [],
        "online": {
            "provider": "clawhub",
            "attempted": false,
            "ok": false,
            "cached": false,
            "query": query,
            "error": "online_disabled",
            "verified_count": 0,
        }
    })
}

fn is_clawhub_skill_id(skill_id: &str) -> bool {
    skill_id.starts_with("clawhub:") || skill_id.starts_with("clawhub.")
}

fn parse_clawhub_skill_id(skill_id: &str) -> Option<(String, String)> {
    let trimmed = skill_id.trim().to_ascii_lowercase();
    let (owner, slug) = if let Some(rest) = trimmed.strip_prefix("clawhub:") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 {
            return None;
        }
        (parts[0], parts[1])
    } else if let Some(rest) = trimmed.strip_prefix("clawhub.") {
        let parts: Vec<&str> = rest.split('.').collect();
        if parts.len() != 2 {
            return None;
        }
        (parts[0], parts[1])
    } else {
        return None;
    };
    if !clawhub_owner_re().is_match(owner) || !clawhub_slug_re().is_match(slug) {
        return None;
    }
    let display = format!("clawhub:{owner}/{slug}");
    if display.len() > 128 {
        return None;
    }
    Some((owner.to_owned(), slug.to_owned()))
}

fn approved_https_url(raw: &str, allowed_hosts: &[&str]) -> bool {
    if raw.is_empty() || raw.contains('\r') || raw.contains('\n') || raw.contains('\t') {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !allowed_hosts.contains(&host) {
        return false;
    }
    if parsed.authority().contains('@') {
        return false;
    }
    matches!(parsed.port(), None | Some(443))
}

fn clean_catalog_text(raw: &str, max_chars: usize) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\t' || (ch as u32) >= 32 {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

fn catalog_text_val(val: Option<&Value>, max_chars: usize) -> String {
    clean_catalog_text(&value_as_py_str(val), max_chars)
}

fn first_truthy_val<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a Value> {
    candidates.iter().flatten().copied().find(|v| py_truthy(v))
}

fn canonical_clawhub_page_url(val: Option<&Value>) -> String {
    let mut raw = catalog_text_val(val, 2_048);
    if raw.starts_with('/') {
        raw = format!("{CLAWHUB_BASE_URL}{raw}");
    }
    if approved_https_url(&raw, CLAWHUB_ALLOWED_HOSTS) {
        raw
    } else {
        String::new()
    }
}

fn parse_retry_after(raw: Option<&str>) -> Option<i64> {
    let slice: String = raw?.chars().take(16).collect();
    let val = slice.trim().parse::<i64>().ok()?;
    Some(val.clamp(1, 3_600))
}

fn map_clawhub_http_status(
    status: u16,
    headers: &HashMap<String, String>,
) -> Result<(), ClawHubFailure> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    if status == 429 {
        let retry_after = parse_retry_after(headers.get("retry-after").map(String::as_str));
        return Err(ClawHubFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "online_rate_limited",
            "The online skill registry is rate-limited; try again later.",
            retry_after,
        ));
    }
    if status == 401 || status == 403 {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_access_blocked",
            "The selected online skill is not publicly installable.",
            None,
        ));
    }
    if status == 404 || status == 410 {
        return Err(ClawHubFailure::new(
            StatusCode::NOT_FOUND,
            "online_release_not_found",
            "The selected online skill release is no longer available.",
            None,
        ));
    }
    Err(ClawHubFailure::new(
        StatusCode::BAD_GATEWAY,
        "online_upstream_error",
        format!("ClawHub returned HTTP {status}"),
        None,
    ))
}

fn map_outbound_err(err: http_client::OutboundError) -> ClawHubFailure {
    if err.timed_out {
        ClawHubFailure::new(
            StatusCode::GATEWAY_TIMEOUT,
            "online_timeout",
            err.detail,
            None,
        )
    } else {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_unavailable",
            err.detail,
            None,
        )
    }
}

fn parse_clawhub_search_hits(body: &[u8]) -> Result<Vec<ClawHubSearchHit>, ClawHubFailure> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub search returned invalid JSON.",
            None,
        )
    })?;
    let rows = parsed
        .get("results")
        .or_else(|| parsed.get("items"))
        .or_else(|| parsed.get("skills"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ClawHubFailure::new(
                StatusCode::BAD_GATEWAY,
                "online_invalid_response",
                "ClawHub search returned an invalid result list.",
                None,
            )
        })?;
    let empty = Map::new();
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for row in rows.iter().take(12) {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let owner_obj = obj
            .get("owner")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let owner_str_val = obj.get("owner").filter(|v| v.is_string());
        let publisher = obj
            .get("publisher")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let native = obj
            .get("native")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let native_skill = native
            .get("skill")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let stats = obj
            .get("stats")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .or_else(|| native_skill.get("stats").and_then(Value::as_object))
            .unwrap_or(&empty);

        let owner_val = first_truthy_val(&[
            obj.get("ownerHandle"),
            owner_obj.get("handle"),
            owner_str_val,
            publisher.get("handle"),
            native.get("ownerHandle"),
        ]);
        let owner = catalog_text_val(owner_val, 64).to_ascii_lowercase();
        let slug = catalog_text_val(obj.get("slug"), 96).to_ascii_lowercase();
        if !clawhub_owner_re().is_match(&owner) || !clawhub_slug_re().is_match(&slug) {
            continue;
        }
        let display_id = format!("clawhub:{owner}/{slug}");
        if display_id.len() > 128 || !seen.insert(display_id) {
            continue;
        }

        let mut tags = Vec::new();
        if let Some(arr) = obj
            .get("topics")
            .or_else(|| native_skill.get("topics"))
            .or_else(|| obj.get("tags"))
            .and_then(Value::as_array)
        {
            for item in arr.iter().take(12) {
                let tag = catalog_text_val(Some(item), 64);
                if !tag.is_empty() {
                    tags.push(tag);
                }
            }
        }

        let downloads = match first_truthy_val(&[obj.get("downloads"), stats.get("downloads")]) {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
            Some(Value::Bool(b)) => i64::from(*b),
            _ => 0,
        }
        .clamp(0, i32::MAX as i64);

        let mut version = catalog_text_val(
            first_truthy_val(&[obj.get("version"), obj.get("latestVersion")]),
            64,
        );
        if !version.is_empty() && !clawhub_version_re().is_match(&version) {
            version.clear();
        }

        let author =
            first_truthy_val(&[publisher.get("displayName"), owner_obj.get("displayName")])
                .map(|v| catalog_text_val(Some(v), 120))
                .unwrap_or_else(|| clean_catalog_text(&owner, 120));
        let official = obj.get("official").is_some_and(py_truthy)
            || publisher.get("official").is_some_and(py_truthy);
        let name = first_truthy_val(&[
            obj.get("displayName"),
            native_skill.get("displayName"),
            obj.get("name"),
        ])
        .map(|v| catalog_text_val(Some(v), 160))
        .unwrap_or_else(|| clean_catalog_text(&slug, 160));
        let description = catalog_text_val(
            first_truthy_val(&[
                obj.get("summary"),
                obj.get("description"),
                native_skill.get("summary"),
            ]),
            400,
        );
        let canonical_raw = if let Some(links) = obj.get("links").and_then(Value::as_object) {
            first_truthy_val(&[
                obj.get("canonicalUrl"),
                links.get("canonical"),
                obj.get("homepage"),
            ])
        } else {
            first_truthy_val(&[obj.get("canonicalUrl"), obj.get("homepage")])
        };
        let mut homepage = canonical_clawhub_page_url(canonical_raw);
        if homepage.is_empty() {
            homepage = format!("{CLAWHUB_BASE_URL}/{owner}/{slug}");
        }
        let featured = obj.get("featured").is_some_and(py_truthy) || official;

        hits.push(ClawHubSearchHit {
            owner,
            slug,
            name,
            description,
            tags,
            author,
            homepage,
            featured,
            official,
            downloads,
            version,
        });
    }
    Ok(hits)
}

fn validate_clawhub_verify_envelope(
    envelope: &Value,
    owner: &str,
    slug: &str,
    requested_version: Option<&str>,
) -> Result<ClawHubVerifiedMeta, ClawHubFailure> {
    let Some(obj) = envelope.as_object() else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub verification returned a non-object response.",
            None,
        ));
    };
    let returned_owner = catalog_text_val(
        first_truthy_val(&[
            obj.get("publisherHandle"),
            obj.get("ownerHandle"),
            obj.get("owner").filter(|v| v.is_string()),
        ]),
        64,
    )
    .to_ascii_lowercase();
    let returned_slug = catalog_text_val(obj.get("slug"), 96).to_ascii_lowercase();
    let returned_version = catalog_text_val(obj.get("version"), 64);

    if returned_owner != owner
        || returned_slug != slug
        || !clawhub_version_re().is_match(&returned_version)
        || requested_version.is_some_and(|req| returned_version != req)
    {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_verification_mismatch",
            "ClawHub verification identity did not match the requested skill.",
            None,
        ));
    }

    let security = obj.get("security").and_then(Value::as_object);
    let clean = obj.get("ok") == Some(&Value::Bool(true))
        && obj.get("decision").and_then(Value::as_str) == Some("pass")
        && security
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            == Some("clean")
        && security
            .and_then(|s| s.get("passed"))
            .is_none_or(|v| v == &Value::Bool(true));
    if !clean {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_verification_not_clean",
            "ClawHub has not produced a clean, installable verification for this exact release.",
            None,
        ));
    }

    let homepage = canonical_clawhub_page_url(obj.get("pageUrl"));
    let author = catalog_text_val(obj.get("publisherDisplayName"), 120);
    let signed = obj
        .get("signature")
        .and_then(Value::as_object)
        .and_then(|sig| sig.get("status"))
        .is_some_and(|s| !s.is_null() && s.as_str() != Some("unsigned"));

    Ok(ClawHubVerifiedMeta {
        version: returned_version,
        homepage,
        author,
        signed,
    })
}

async fn fetch_clawhub_verify_envelope(
    owner: &str,
    slug: &str,
    requested_version: Option<&str>,
) -> Result<(Value, ClawHubVerifiedMeta), ClawHubFailure> {
    if let Some(ver) = requested_version.filter(|v| !v.is_empty()) {
        if !clawhub_version_re().is_match(ver) {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_invalid_revision",
                "Invalid online skill version.",
                None,
            ));
        }
    }
    let enc_slug = percent_encode_component(slug);
    let enc_owner = percent_encode_component(owner);
    let ver_param = match requested_version.filter(|v| !v.is_empty()) {
        Some(v) => format!("version={}", percent_encode_component(v)),
        None => "tag=latest".to_owned(),
    };
    let url = format!(
        "{CLAWHUB_BASE_URL}/api/v1/skills/{enc_slug}/verify?owner={enc_owner}&ownerHandle={enc_owner}&{ver_param}"
    );
    let req_headers = [
        ("Accept".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
    ];
    let resp = http_client::request_bytes(
        "GET",
        &url,
        &req_headers,
        None,
        CLAWHUB_SEARCH_TIMEOUT_SECS,
        false,
        CLAWHUB_JSON_MAX_BYTES,
    )
    .await
    .map_err(map_outbound_err)?;
    map_clawhub_http_status(resp.status, &resp.headers)?;
    let envelope: Value = serde_json::from_slice(&resp.body).map_err(|_| {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub verification returned invalid JSON.",
            None,
        )
    })?;
    let meta = validate_clawhub_verify_envelope(&envelope, owner, slug, requested_version)?;
    Ok((envelope, meta))
}

async fn verify_clawhub_candidate_cached(
    hit: ClawHubSearchHit,
) -> (
    ClawHubSearchHit,
    Result<ClawHubVerifiedMeta, ClawHubFailure>,
) {
    let ver_key = if hit.version.is_empty() {
        "latest".to_owned()
    } else {
        hit.version.clone()
    };
    let cache_key = (hit.owner.clone(), hit.slug.clone(), ver_key.clone());
    let fail_key = format!("verify:{}/{}:{ver_key}", hit.owner, hit.slug);
    let now = Instant::now();
    let cached = {
        clawhub_verify_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key, now)
    };
    if let Some(cached) = cached {
        return (hit, Ok(cached));
    }
    let failed = {
        clawhub_failure_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&fail_key, now)
    };
    if let Some(failed) = failed {
        return (hit, Err(failed));
    }
    let req_ver = (!hit.version.is_empty()).then_some(hit.version.as_str());
    match fetch_clawhub_verify_envelope(&hit.owner, &hit.slug, req_ver).await {
        Ok((_env, meta)) => {
            clawhub_verify_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key, meta.clone(), Instant::now());
            (hit, Ok(meta))
        }
        Err(err) => {
            clawhub_failure_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(fail_key, err.clone(), Instant::now());
            (hit, Err(err))
        }
    }
}

fn extract_clawhub_manifest(
    envelope: &Value,
) -> Result<(Option<Map<String, Value>>, Vec<String>, String), ClawHubFailure> {
    let page_url = canonical_clawhub_page_url(envelope.get("pageUrl"));
    let mut ignored_paths = vec!["_meta.json".to_owned()];

    let files_opt = envelope
        .get("artifact")
        .and_then(Value::as_object)
        .and_then(|a| a.get("files"));
    let Some(files_val) = files_opt.filter(|v| !v.is_null()) else {
        if let Some(card_path) = envelope
            .get("card")
            .and_then(Value::as_object)
            .and_then(|c| c.get("path"))
            .map(|v| catalog_text_val(Some(v), 512))
            .filter(|s| !s.is_empty())
        {
            ignored_paths.push(card_path);
        }
        return Ok((None, ignored_paths, page_url));
    };
    let Some(rows) = files_val.as_array() else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub verification returned an invalid file manifest.",
            None,
        ));
    };
    if rows.is_empty() || rows.len() > CLAWHUB_MAX_MANIFEST_FILES {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub verification did not contain a bounded file manifest.",
            None,
        ));
    }
    let mut manifest = Map::new();
    let mut total: u64 = 0;
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest entry is invalid.",
                None,
            ));
        };
        let path = catalog_text_val(obj.get("path"), 512);
        if path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.split('/').any(|p| p == "..")
            || manifest.contains_key(&path)
        {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an unsafe path.",
                None,
            ));
        }
        let size_i64 = match obj.get("size") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an invalid size.",
                None,
            )
        })?;
        let digest = value_as_py_str(obj.get("sha256")).to_ascii_lowercase();
        if size_i64 < 0 || !hex_64_re().is_match(&digest) {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an invalid digest.",
                None,
            ));
        }
        let size = size_i64 as u64;
        total = total.saturating_add(size);
        if total > INSTALL_MAX_BYTES as u64 {
            return Err(ClawHubFailure::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "online_package_too_large",
                "ClawHub package exceeds the 25 MiB product budget.",
                None,
            ));
        }
        manifest.insert(path, json!({ "size": size, "sha256": digest }));
    }
    if !manifest.contains_key("SKILL.md") {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub package manifest does not contain SKILL.md.",
            None,
        ));
    }
    if let Some(card_path) = envelope
        .get("card")
        .and_then(Value::as_object)
        .and_then(|c| c.get("path"))
        .map(|v| catalog_text_val(Some(v), 512))
        .filter(|s| !s.is_empty() && !manifest.contains_key(s))
    {
        ignored_paths.push(card_path);
    }
    Ok((Some(manifest), ignored_paths, page_url))
}

fn validate_clawhub_github_handoff(body: &Value) -> Result<(String, String), ClawHubFailure> {
    if body.get("sourceRef").and_then(Value::as_str) != Some("public-github") {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_download_unsupported",
            "ClawHub returned an unsupported download descriptor.",
            None,
        ));
    }
    let repo = value_as_py_str(body.get("repo"));
    let commit = value_as_py_str(body.get("commit")).to_ascii_lowercase();
    let subdir = value_as_py_str(body.get("path"))
        .trim_matches('/')
        .to_owned();
    let content_hash = value_as_py_str(body.get("contentHash")).to_ascii_lowercase();
    let archive_url = value_as_py_str(body.get("archiveUrl"));
    if !github_repo_re().is_match(&repo)
        || !hex_40_re().is_match(&commit)
        || subdir.is_empty()
        || subdir.starts_with('/')
        || subdir.contains('\\')
        || subdir.split('/').any(|p| p == "..")
        || !hex_64_re().is_match(&content_hash)
        || !archive_url.starts_with("https://codeload.github.com/")
        || !approved_https_url(&archive_url, CODELOAD_ALLOWED_HOSTS)
    {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub returned an invalid GitHub source handoff.",
            None,
        ));
    }
    let Ok(parsed) = Url::parse(&archive_url) else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub returned an invalid GitHub source handoff.",
            None,
        ));
    };
    let expected_path = format!("/{repo}/zip/{commit}");
    if !parsed.path().eq_ignore_ascii_case(&expected_path) {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub GitHub handoff did not bind the declared commit.",
            None,
        ));
    }
    Ok((archive_url, subdir))
}

#[allow(clippy::too_many_arguments)]
async fn handle_catalog_search(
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
    let normalized_q = clean_catalog_text(&q, 160).to_ascii_lowercase();
    if !online_catalog_enabled() {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &online_disabled_search_payload(&normalized_q),
            request_id,
        ));
    }

    let limit_usize = limit as usize;
    let search_fail_key = format!("search:{normalized_q}");
    let recent_fail = {
        clawhub_failure_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&search_fail_key, Instant::now())
    };
    if let Some(recent_fail) = recent_fail {
        let payload = json!({
            "catalog": [],
            "online": {
                "provider": "clawhub",
                "attempted": true,
                "ok": false,
                "cached": true,
                "query": normalized_q,
                "error": recent_fail.code,
                "retry_after": recent_fail.retry_after,
                "verified_count": 0,
            }
        });
        return Some(v4_conditional_read_response(
            method, headers, &payload, request_id,
        ));
    }

    let cache_key = (normalized_q.clone(), limit_usize);
    let mut cache_hit = false;
    let cached_hits = {
        clawhub_search_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key, Instant::now())
    };
    let hits = if let Some(cached) = cached_hits {
        cache_hit = true;
        cached
    } else {
        let search_url = format!(
            "{CLAWHUB_BASE_URL}/api/v1/search?q={}&limit={limit_usize}",
            percent_encode_component(&normalized_q),
        );
        let req_headers = [
            ("Accept".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
        ];
        let fetched = async {
            let resp = http_client::request_bytes(
                "GET",
                &search_url,
                &req_headers,
                None,
                CLAWHUB_SEARCH_TIMEOUT_SECS,
                false,
                CLAWHUB_JSON_MAX_BYTES,
            )
            .await
            .map_err(map_outbound_err)?;
            map_clawhub_http_status(resp.status, &resp.headers)?;
            parse_clawhub_search_hits(&resp.body)
        }
        .await;
        match fetched {
            Ok(rows) => {
                clawhub_search_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, rows.clone(), Instant::now());
                rows
            }
            Err(fail) => {
                clawhub_failure_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(search_fail_key, fail.clone(), Instant::now());
                let payload = json!({
                    "catalog": [],
                    "online": {
                        "provider": "clawhub",
                        "attempted": true,
                        "ok": false,
                        "cached": false,
                        "query": normalized_q,
                        "error": fail.code,
                        "retry_after": fail.retry_after,
                        "verified_count": 0,
                    }
                });
                return Some(v4_conditional_read_response(
                    method, headers, &payload, request_id,
                ));
            }
        }
    };

    let selected: Vec<ClawHubSearchHit> = hits.into_iter().take(limit_usize).collect();
    let total = selected.len();
    let mut verified_slots: Vec<
        Option<(
            ClawHubSearchHit,
            Result<ClawHubVerifiedMeta, ClawHubFailure>,
        )>,
    > = (0..total).map(|_| None).collect();
    let mut join_set = tokio::task::JoinSet::new();
    let mut iter = selected.into_iter().enumerate();
    for _ in 0..CLAWHUB_VERIFY_CONCURRENCY {
        if let Some((idx, hit)) = iter.next() {
            join_set.spawn(async move { (idx, verify_clawhub_candidate_cached(hit).await) });
        }
    }
    while let Some(joined) = join_set.join_next().await {
        if let Ok((idx, outcome)) = joined {
            verified_slots[idx] = Some(outcome);
        }
        if let Some((idx, hit)) = iter.next() {
            join_set.spawn(async move { (idx, verify_clawhub_candidate_cached(hit).await) });
        }
    }

    let project_path = decode_proxy_path_arg(query, "project_path");
    let data_dir = routes.data_dir();
    let installed_packages = tokio::task::spawn_blocking(move || {
        scan_skills(&data_dir, project_path.as_deref(), owner_user_id, false).unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let mut installed_by_catalog: HashMap<String, (String, String)> = HashMap::new();
    for pkg in &installed_packages {
        let Some(mem_id) = pkg.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(cid) = pkg
            .get("catalog_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let rev = pkg
                .get("source_revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            installed_by_catalog.insert(cid.to_owned(), (mem_id.to_owned(), rev));
        }
    }

    let mut catalog = Vec::with_capacity(total);
    let mut verified_count = 0usize;
    let mut max_retry_after: Option<i64> = None;
    for slot in verified_slots.into_iter().flatten() {
        let (hit, verify_res) = slot;
        let display_id = format!("clawhub:{}/{}", hit.owner, hit.slug);
        let dot_id = format!("clawhub.{}.{}", hit.owner, hit.slug);
        let installed = installed_by_catalog
            .get(&display_id)
            .or_else(|| installed_by_catalog.get(&dot_id));
        let (source_revision, verified, signed, installable, unavailable_reason, homepage, author) =
            match verify_res {
                Ok(meta) => {
                    verified_count += 1;
                    let hp = if !meta.homepage.is_empty() {
                        meta.homepage
                    } else {
                        hit.homepage
                    };
                    let au = if !meta.author.is_empty() {
                        meta.author
                    } else {
                        hit.author
                    };
                    (meta.version, true, meta.signed, true, String::new(), hp, au)
                }
                Err(fail) => {
                    if let Some(ra) = fail.retry_after {
                        max_retry_after = Some(max_retry_after.map_or(ra, |cur| cur.max(ra)));
                    }
                    (
                        String::new(),
                        false,
                        false,
                        false,
                        fail.detail,
                        hit.homepage,
                        hit.author,
                    )
                }
            };
        let installed_memory_id = installed.map(|(id, _)| id.clone()).unwrap_or_default();
        let installed_source_revision = installed.map(|(_, rev)| rev.clone()).unwrap_or_default();
        let update_available = !installed_source_revision.is_empty()
            && !source_revision.is_empty()
            && installed_source_revision != source_revision;
        catalog.push(json!({
            "id": display_id,
            "catalog_id": display_id,
            "name": hit.name,
            "description": hit.description,
            "tags": hit.tags,
            "author": author,
            "publisher": hit.owner,
            "category": "ClawHub",
            "homepage": homepage,
            "featured": hit.featured,
            "official": hit.official,
            "downloads": hit.downloads,
            "source": "clawhub",
            "source_revision": source_revision,
            "verified": verified,
            "signed": signed,
            "installable": installable,
            "unavailable_reason": unavailable_reason,
            "installed": installed.is_some(),
            "installed_memory_id": installed_memory_id,
            "installed_source_revision": installed_source_revision,
            "update_available": update_available,
        }));
    }

    let payload = json!({
        "catalog": catalog,
        "online": {
            "provider": "clawhub",
            "attempted": true,
            "ok": true,
            "cached": cache_hit,
            "query": normalized_q,
            "result_count": catalog.len(),
            "verified_count": verified_count,
            "retry_after": max_retry_after,
        }
    });
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

struct CatalogArchiveInstallRequest {
    data_dir: PathBuf,
    owner_user_id: i64,
    scope: String,
    project_path: Option<String>,
    overwrite: bool,
    archive_bytes: Vec<u8>,
    catalog_id: String,
    prepare_catalog_id: Option<String>,
    subdir: Option<String>,
    expected_content_sha256: Option<String>,
    expected_file_manifest: Option<Map<String, Value>>,
    ignored_archive_paths: Vec<String>,
    source_revision: String,
    source_registry: String,
    source_url: String,
}

enum CatalogInstallFailure {
    Problem {
        status: StatusCode,
        code: &'static str,
        detail: String,
    },
    Internal(String),
}

fn ensure_contained_directory(base: &Path, target: &Path) -> Result<PathBuf, String> {
    let base_canon = fs::canonicalize(base)
        .map_err(|e| format!("Cannot resolve install base directory: {e}"))?;
    let rel = target
        .strip_prefix(base)
        .map_err(|_| "Skill destination escapes the install root".to_owned())?;
    let mut cursor = base_canon.clone();
    for component in rel.components() {
        cursor.push(component);
        match fs::create_dir(&cursor) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("Cannot create skill directory: {err}")),
        }
        let meta = fs::symlink_metadata(&cursor)
            .map_err(|err| format!("Cannot stat skill directory: {err}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("Skill installation directory must not be a symlink".to_owned());
        }
    }
    let final_canon = fs::canonicalize(&cursor)
        .map_err(|err| format!("Cannot canonicalize skill directory: {err}"))?;
    if !final_canon.starts_with(&base_canon) {
        return Err("Skill destination escapes the install root".to_owned());
    }
    Ok(final_canon)
}

fn install_catalog_archive_blocking(
    req: CatalogArchiveInstallRequest,
) -> Result<Value, CatalogInstallFailure> {
    let target_root = if req.scope == "global" {
        fs::create_dir_all(&req.data_dir).map_err(|e| {
            CatalogInstallFailure::Internal(format!("Cannot create data directory: {e}"))
        })?;
        let desired = owner_global_skills_dir(&req.data_dir, req.owner_user_id);
        ensure_contained_directory(&req.data_dir, &desired)
            .map_err(CatalogInstallFailure::Internal)?
    } else {
        let Some(proj) = req.project_path.as_deref() else {
            return Err(CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail: "Select an existing absolute project directory".to_owned(),
            });
        };
        let proj_path = Path::new(proj);
        if !proj_path.is_absolute() || !proj_path.is_dir() {
            return Err(CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail: "Select an existing absolute project directory".to_owned(),
            });
        }
        let desired = proj_path.join(".tofu").join("skills");
        ensure_contained_directory(proj_path, &desired).map_err(|detail| {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail,
            }
        })?
    };

    let lock_path = target_root.join(".install.lock");
    if fs::symlink_metadata(&lock_path)
        .is_ok_and(|meta| meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(CatalogInstallFailure::Internal(
            "Skill install lock path is not a regular file".to_owned(),
        ));
    }
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot open install lock: {e}")))?;
    fs2::FileExt::lock_exclusive(&lock_file)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot lock install root: {e}")))?;

    let tmp = tempfile::tempdir()
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot create temp dir: {e}")))?;
    let archive_path = tmp.path().join("source.zip");
    fs::write(&archive_path, &req.archive_bytes)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot write temp archive: {e}")))?;

    let mut prep_payload = Map::new();
    prep_payload.insert("scope".to_owned(), json!(req.scope));
    prep_payload.insert("source_kind".to_owned(), json!("bytes"));
    prep_payload.insert("source_path".to_owned(), json!(archive_path));
    prep_payload.insert(
        "extract_dir".to_owned(),
        json!(tmp.path().join("extracted")),
    );
    prep_payload.insert("max_bytes".to_owned(), json!(INSTALL_MAX_BYTES));
    if let Some(ref subdir) = req.subdir {
        prep_payload.insert("subdir".to_owned(), json!(subdir));
    }
    if let Some(ref sha) = req.expected_content_sha256 {
        prep_payload.insert("expected_content_sha256".to_owned(), json!(sha));
    }
    if let Some(ref manifest) = req.expected_file_manifest {
        prep_payload.insert(
            "expected_file_manifest".to_owned(),
            Value::Object(manifest.clone()),
        );
    }
    if !req.ignored_archive_paths.is_empty() {
        prep_payload.insert(
            "ignored_archive_paths".to_owned(),
            json!(req.ignored_archive_paths),
        );
    }
    let has_seal = req
        .expected_content_sha256
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || req
            .expected_file_manifest
            .as_ref()
            .is_some_and(|m| !m.is_empty());
    if has_seal {
        if let Some(ref prep_cid) = req.prepare_catalog_id {
            prep_payload.insert("catalog_id".to_owned(), json!(prep_cid));
        }
    }
    if !req.source_revision.is_empty() {
        prep_payload.insert("source_revision".to_owned(), json!(req.source_revision));
    }
    if !req.source_registry.is_empty() {
        prep_payload.insert("source_registry".to_owned(), json!(req.source_registry));
    }
    if req.source_url.starts_with("https://") {
        prep_payload.insert("source_url".to_owned(), json!(req.source_url));
    }

    let prepared = installer::op_install_prepare(&Value::Object(prep_payload)).map_err(|err| {
        let lower = err.message.to_ascii_lowercase();
        if lower.contains("digest mismatch")
            || (lower.contains("manifest") && lower.contains("does not match"))
        {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "integrity_mismatch",
                detail: err.message,
            }
        } else if err.error_type == "InstallerError" {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_package",
                detail: err.message,
            }
        } else {
            CatalogInstallFailure::Internal(err.message)
        }
    })?;

    let derived_skill_id = prepared
        .get("skill_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no skill_id".into()))?;
    let content_sha256 = prepared
        .get("content_sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if !req.overwrite && target_root.join(derived_skill_id).exists() {
        return Err(CatalogInstallFailure::Problem {
            status: StatusCode::CONFLICT,
            code: "already_installed",
            detail: format!(
                "Skill '{derived_skill_id}' is already installed; set overwrite=true to replace it"
            ),
        });
    }

    let staged = installer::op_install_stage(&json!({
        "skill_root": prepared["skill_root"],
        "target_root": target_root,
        "skill_id": derived_skill_id,
        "content_sha256": content_sha256,
        "overwrite": req.overwrite,
        "catalog_id": req.catalog_id,
        "source_revision": req.source_revision,
        "source_registry": req.source_registry,
        "source_url": req.source_url,
        "owner_user_id": req.owner_user_id,
        "max_bytes": INSTALL_MAX_BYTES,
    }))
    .map_err(|err| {
        if err
            .message
            .to_ascii_lowercase()
            .contains("already installed")
        {
            CatalogInstallFailure::Problem {
                status: StatusCode::CONFLICT,
                code: "already_installed",
                detail: err.message,
            }
        } else if err.error_type == "InstallerError" {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_package",
                detail: err.message,
            }
        } else {
            CatalogInstallFailure::Internal(err.message)
        }
    })?;

    let target_id = staged
        .get("target_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no target_id".into()))?;
    let target_str = staged
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no target".into()))?;
    let stage_str = staged
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no stage".into()))?;
    let backup_str = staged
        .get("backup")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no backup".into()))?;
    let replaced = staged
        .get("replaced")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let swap_payload = json!({
        "stage": stage_str,
        "target": target_str,
        "backup": backup_str,
        "replaced": replaced,
    });
    if let Err(err) = installer::op_install_swap(&swap_payload) {
        let _ = fs::remove_dir_all(stage_str);
        return Err(CatalogInstallFailure::Internal(err.message));
    }

    let target_path = Path::new(target_str);
    let SkillReadOutcome::Ok(mut memory) = read_skill_package_record(
        &req.data_dir,
        &target_path.join("SKILL.md"),
        &req.scope,
        target_path,
        target_id,
        req.owner_user_id,
    ) else {
        let _ = installer::op_install_rollback(&json!({
            "target": target_str,
            "backup": backup_str,
            "replaced": replaced,
        }));
        return Err(CatalogInstallFailure::Internal(
            "Installed skill could not be read back; rolled back".to_owned(),
        ));
    };

    let hints = installer::detect_install_hints(target_path);
    if replaced {
        let backup_path = Path::new(backup_str);
        if backup_path.exists() {
            let _ = fs::remove_dir_all(backup_path);
        }
    }

    memory.remove("filepath");
    memory.remove("package_dir");
    Ok(json!({
        "memory": sort_json_value(&Value::Object(memory)),
        "replaced": replaced,
        "install_hints": hints,
        "catalog_id": req.catalog_id,
        "source_revision": req.source_revision,
        "source_registry": req.source_registry,
        "source_url": req.source_url,
        "content_sha256": content_sha256,
        "scripts_executed": false,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn handle_catalog_install(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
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
    let overwrite = parsed.get("overwrite").is_some_and(py_truthy);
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
    let project_path = if scope == "project" {
        let proj = decode_proxy_path_arg(query, "project_path").unwrap_or_default();
        let is_valid_dir = !proj.is_empty()
            && Path::new(&proj).is_absolute()
            && tokio::fs::metadata(&proj)
                .await
                .is_ok_and(|meta| meta.is_dir());
        if !is_valid_dir {
            return Some(v4_bad_request(
                method,
                "Select an existing absolute project directory",
                path,
                request_id,
            ));
        }
        Some(proj)
    } else {
        None
    };

    let install_req = if !is_clawhub_skill_id(&skill_id) {
        // Branch A — Sealed curated catalog.
        let Some(entry) = sealed_catalog()
            .into_iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(skill_id.as_str()))
        else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "unknown_skill",
                &format!("Unknown catalog skill: {skill_id}"),
                path,
                request_id,
            ));
        };
        if !entry
            .get("installable")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            let reason = entry
                .get("unavailable_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("This catalog skill is not installable.");
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "catalog_entry_unavailable",
                reason,
                path,
                request_id,
            ));
        }
        let download_url = entry
            .get("download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let expected_sha256 = entry
            .get("content_sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let entry_revision = entry
            .get("source_revision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !download_url.starts_with("https://codeload.github.com/")
            || !approved_https_url(&download_url, CODELOAD_ALLOWED_HOSTS)
            || !hex_40_re().is_match(&entry_revision)
            || !hex_64_re().is_match(&expected_sha256)
            || !download_url.contains(&entry_revision)
        {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_catalog_seal",
                &format!("Skill '{skill_id}' has an invalid immutable catalog seal"),
                path,
                request_id,
            ));
        }
        if !source_revision.is_empty() && source_revision != entry_revision {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "catalog_revision_changed",
                "The catalog entry changed after discovery; search again before installing it.",
                path,
                request_id,
            ));
        }

        let resp = match http_client::request_bytes(
            "GET",
            &download_url,
            &[],
            None,
            CATALOG_DOWNLOAD_TIMEOUT_SECS,
            true,
            CATALOG_DOWNLOAD_MAX_BYTES,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                let status = if err.timed_out {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return Some(v4_problem_with_code(
                    method,
                    status,
                    "download_failed",
                    &err.detail,
                    path,
                    request_id,
                ));
            }
        };
        if !(200..300).contains(&resp.status) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "download_failed",
                &format!("Failed to download catalog archive (HTTP {})", resp.status),
                path,
                request_id,
            ));
        }

        let subdir = entry
            .get("subdir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let homepage = entry
            .get("homepage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        CatalogArchiveInstallRequest {
            data_dir: routes.data_dir(),
            owner_user_id,
            scope,
            project_path,
            overwrite,
            archive_bytes: resp.body,
            catalog_id: skill_id.clone(),
            prepare_catalog_id: Some(skill_id),
            subdir,
            expected_content_sha256: Some(expected_sha256),
            expected_file_manifest: None,
            ignored_archive_paths: Vec::new(),
            source_revision: entry_revision,
            source_registry: "curated".to_owned(),
            source_url: homepage,
        }
    } else {
        // Branch B — ClawHub verified online install.
        if !online_catalog_enabled() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::FORBIDDEN,
                "online_disabled",
                "Online skill catalog is disabled.",
                path,
                request_id,
            ));
        }
        let Some((owner, slug)) = parse_clawhub_skill_id(&skill_id) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_clawhub_id",
                "Invalid ClawHub skill_id; expected clawhub:{owner}/{slug}",
                path,
                request_id,
            ));
        };
        if source_revision.is_empty() || !clawhub_version_re().is_match(&source_revision) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "online_revision_required",
                "An exact source_revision is required for ClawHub skill installs.",
                path,
                request_id,
            ));
        }

        // Fresh (non-cached) verify call; fail closed unless clean pass.
        let (envelope, _meta) =
            match fetch_clawhub_verify_envelope(&owner, &slug, Some(&source_revision)).await {
                Ok(pair) => pair,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };

        let (expected_manifest, hosted_ignored, page_url) =
            match extract_clawhub_manifest(&envelope) {
                Ok(v) => v,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };

        let download_url = format!(
            "{CLAWHUB_BASE_URL}/api/v1/download?slug={}&version={}",
            percent_encode_component(&slug),
            percent_encode_component(&source_revision),
        );
        let dl_headers = [
            (
                "Accept".to_owned(),
                "application/zip, application/json".to_owned(),
            ),
            ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
        ];
        let dl_resp = match http_client::request_bytes(
            "GET",
            &download_url,
            &dl_headers,
            None,
            CATALOG_DOWNLOAD_TIMEOUT_SECS,
            true,
            CATALOG_DOWNLOAD_MAX_BYTES,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                let fail = map_outbound_err(err);
                return Some(v4_problem_with_code(
                    method,
                    fail.status,
                    &fail.code,
                    &fail.detail,
                    path,
                    request_id,
                ));
            }
        };
        if let Err(fail) = map_clawhub_http_status(dl_resp.status, &dl_resp.headers) {
            return Some(v4_problem_with_code(
                method,
                fail.status,
                &fail.code,
                &fail.detail,
                path,
                request_id,
            ));
        }

        let content_type = dl_resp
            .headers
            .get("content-type")
            .map(|s| {
                s.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let is_zip = dl_resp.body.starts_with(b"PK\x03\x04")
            || matches!(
                content_type.as_str(),
                "application/zip" | "application/x-zip-compressed"
            );

        let (archive_bytes, subdir, ignored_archive_paths) = if is_zip {
            (dl_resp.body, None, hosted_ignored)
        } else {
            let descriptor: Value = match serde_json::from_slice::<Value>(&dl_resp.body) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::BAD_GATEWAY,
                        "online_download_invalid",
                        "ClawHub download was neither a zip archive nor a valid source handoff.",
                        path,
                        request_id,
                    ));
                }
            };
            let (handoff_url, handoff_subdir) = match validate_clawhub_github_handoff(&descriptor) {
                Ok(v) => v,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };
            let handoff_resp = match http_client::request_bytes(
                "GET",
                &handoff_url,
                &[],
                None,
                CATALOG_DOWNLOAD_TIMEOUT_SECS,
                true,
                CATALOG_DOWNLOAD_MAX_BYTES,
            )
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    let fail = map_outbound_err(err);
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };
            if !(200..300).contains(&handoff_resp.status) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "download_failed",
                    &format!(
                        "Failed to download ClawHub GitHub archive (HTTP {})",
                        handoff_resp.status
                    ),
                    path,
                    request_id,
                ));
            }
            (handoff_resp.body, Some(handoff_subdir), Vec::new())
        };

        let display_catalog_id = format!("clawhub:{owner}/{slug}");
        let prepare_catalog_id = format!("clawhub.{owner}.{slug}");
        let resolved_url = if !page_url.is_empty() {
            page_url
        } else {
            format!("{CLAWHUB_BASE_URL}/{owner}/{slug}")
        };
        CatalogArchiveInstallRequest {
            data_dir: routes.data_dir(),
            owner_user_id,
            scope,
            project_path,
            overwrite,
            archive_bytes,
            catalog_id: display_catalog_id,
            prepare_catalog_id: Some(prepare_catalog_id),
            subdir,
            expected_content_sha256: None,
            expected_file_manifest: expected_manifest,
            ignored_archive_paths,
            source_revision,
            source_registry: "clawhub".to_owned(),
            source_url: resolved_url,
        }
    };

    match tokio::task::spawn_blocking(move || install_catalog_archive_blocking(install_req)).await {
        Ok(Ok(payload)) => Some(v4_json_response(
            method,
            StatusCode::CREATED,
            &payload,
            request_id,
        )),
        Ok(Err(CatalogInstallFailure::Problem {
            status,
            code,
            detail,
        })) => Some(v4_problem_with_code(
            method, status, code, &detail, path, request_id,
        )),
        Ok(Err(CatalogInstallFailure::Internal(detail))) => {
            Some(v4_internal_error(method, &detail, path, request_id))
        }
        Err(_) => Some(v4_internal_error(
            method,
            "Failed to install skill package",
            path,
            request_id,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_catalog_opt_out_env_values() {
        assert!(env_disables_online(Some("0")));
        assert!(env_disables_online(Some(" 0 ")));
        assert!(env_disables_online(Some("false")));
        assert!(env_disables_online(Some("FALSE")));
        assert!(env_disables_online(Some("no")));
        assert!(env_disables_online(Some("off")));
        assert!(!env_disables_online(Some("1")));
        assert!(!env_disables_online(Some("true")));
        assert!(!env_disables_online(Some("")));
        assert!(!env_disables_online(None));

        let previous = std::env::var("TOFU_SKILLS_ONLINE_CATALOG").ok();
        std::env::set_var("TOFU_SKILLS_ONLINE_CATALOG", "0");
        assert!(!online_catalog_enabled());
        let disabled = online_disabled_search_payload("pdf");
        assert_eq!(disabled["catalog"], json!([]));
        assert_eq!(disabled["online"]["ok"], json!(false));
        assert_eq!(disabled["online"]["error"], json!("online_disabled"));
        match previous {
            Some(val) => std::env::set_var("TOFU_SKILLS_ONLINE_CATALOG", val),
            None => std::env::remove_var("TOFU_SKILLS_ONLINE_CATALOG"),
        }
    }

    #[test]
    fn clawhub_id_parsing_and_validation() {
        assert_eq!(
            parse_clawhub_skill_id("clawhub:alice/my-skill"),
            Some(("alice".to_owned(), "my-skill".to_owned()))
        );
        assert_eq!(
            parse_clawhub_skill_id("clawhub:Alice/Demo_1"),
            Some(("alice".to_owned(), "demo_1".to_owned()))
        );
        assert_eq!(
            parse_clawhub_skill_id("clawhub.alice.demo"),
            Some(("alice".to_owned(), "demo".to_owned()))
        );
        assert_eq!(parse_clawhub_skill_id("clawhub:"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:/demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/a/b"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:../demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/../demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:-bad/demo"), None);
        assert_eq!(parse_clawhub_skill_id("skill-creator"), None);
        assert!(is_clawhub_skill_id("clawhub:alice/demo"));
        assert!(!is_clawhub_skill_id("skill-creator"));
    }

    #[test]
    fn clawhub_verify_envelope_fails_closed_unless_clean_pass() {
        let valid = json!({
            "ok": true,
            "decision": "pass",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "clean", "passed": true },
            "pageUrl": "https://clawhub.ai/alice/demo",
        });
        let meta = validate_clawhub_verify_envelope(&valid, "alice", "demo", Some("1.2.3"))
            .expect("valid clean pass");
        assert_eq!(meta.version, "1.2.3");
        assert_eq!(meta.homepage, "https://clawhub.ai/alice/demo");

        // Wrong version rejected
        assert!(validate_clawhub_verify_envelope(&valid, "alice", "demo", Some("9.9.9")).is_err());
        // Non-clean security rejected
        let dirty = json!({
            "ok": true,
            "decision": "pass",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "flagged" },
        });
        assert!(validate_clawhub_verify_envelope(&dirty, "alice", "demo", Some("1.2.3")).is_err());
        // Non-pass decision rejected
        let denied = json!({
            "ok": true,
            "decision": "deny",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "clean" },
        });
        assert!(validate_clawhub_verify_envelope(&denied, "alice", "demo", Some("1.2.3")).is_err());
    }

    #[test]
    fn bounded_ttl_cache_evicts_by_capacity_and_expiry() {
        let mut cache = BoundedTtlCache::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        cache.insert("a", 1, t0);
        cache.insert("b", 2, t0);
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(10)), Some(1));
        cache.insert("c", 3, t0 + Duration::from_secs(10));
        // "b" was LRU and evicted; "a" and "c" remain.
        assert_eq!(cache.get(&"b", t0 + Duration::from_secs(10)), None);
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(10)), Some(1));
        assert_eq!(cache.get(&"c", t0 + Duration::from_secs(10)), Some(3));
        // Expired after TTL
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(60)), None);
    }
}
