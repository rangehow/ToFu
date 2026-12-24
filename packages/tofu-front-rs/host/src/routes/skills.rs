//! Native Rust handlers for the Skill-package API surface
//! (`packages/tofu-front-rs/host/src/routes/skills.rs` + `skills/{vault,discovery,catalog,install_zip}.rs`
//! and `packages/tofu-knowledge-studio/src/skills/`):
//! - `GET` / `HEAD` `/api/v4/skills`
//! - `GET` / `HEAD` `/api/v4/skills/catalog`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/files`
//! - `GET` / `HEAD` `/api/v4/skills/{skill_id}/env`
//! - `PUT` `/api/v4/skills/{skill_id}/env` (Fernet vault encryption)
//! - `DELETE` `/api/v4/skills/{skill_id}/env/{env_name}`
//! - `POST` `/api/v4/skills/{skill_id}/toggle`
//! - `DELETE` `/api/v4/skills/{skill_id}`
//! - `POST` `/api/v4/skills/{skill_id}/scope`
//! - `GET` / `HEAD` `/api/v4/skills/catalog/search` (bounded ClawHub search + verification)
//! - `POST` `/api/v4/skills/catalog/install` (sealed catalog & ClawHub verified zip installer)
//! - `POST` `/api/v4/skills/install` (multipart zip extraction + validator)

mod catalog;
mod discovery;
mod install_zip;
mod vault;

use self::catalog::{handle_catalog_install, handle_catalog_search};
use self::discovery::{
    copy_dir_recursive, find_skill, list_skill_files, py_truthy, read_skill_package_record,
    scan_skills, toggle_skill_record, SkillMetadataRead, SkillReadOutcome,
};
pub(super) use self::discovery::{toggle_memory_skill_package, SkillToggleError};
use self::vault::{clear_skill_vault_env, handle_env_delete, handle_env_list, handle_env_put};
use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::memory::memory_fs_mutex;
use crate::routes::multipart::{multipart_boundary, parse_multipart, parse_zip_directory};
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id, sort_json_value,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_not_found, v4_payload_too_large, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PERSONAL_USER_ID: i64 = 1;
const SKILL_MD_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SKILL_ROOT_MAX_PACKAGES: usize = 2_000;
const SKILL_ROOT_MAX_SCANNED_ENTRIES: usize = 4_096;
const MANIFEST_MAX_FILES: usize = 2_000;
const MANIFEST_MAX_DIRECTORIES: usize = 2_000;
const MANIFEST_MAX_SCANNED_ENTRIES: usize = 6_000;

const PROJECT_SKILL_SUBDIRS: [&str; 3] = [".tofu/skills", ".agents/skills", ".codex/skills"];

const RESERVED_SKILL_IDS: [&str; 2] = ["catalog", "install"];

const SCRIPT_EXTS: [&str; 12] = [
    ".py", ".sh", ".bash", ".zsh", ".js", ".mjs", ".ts", ".rb", ".pl", ".ps1", ".bat", ".cmd",
];
const DOC_EXTS: [&str; 7] = [".md", ".markdown", ".txt", ".rst", ".pdf", ".html", ".htm"];
const CONFIG_EXTS: [&str; 7] = [".json", ".yaml", ".yml", ".toml", ".ini", ".cfg", ".env"];

static SEALED_CATALOG: OnceLock<Vec<Value>> = OnceLock::new();

pub(crate) fn sealed_catalog() -> Vec<Value> {
    let base = SEALED_CATALOG.get_or_init(|| {
        serde_json::from_str::<Vec<Value>>(include_str!("skills_catalog.json")).unwrap_or_default()
    });
    let active = tofu_model_routing::catalog_overlay::active_catalog_overlay();
    tofu_model_routing::catalog_overlay::merge_skills_catalog_with_overlay(base, active.as_deref())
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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
    decode_proxy_path_raw(query_param(query, name))
}

fn decode_proxy_path_raw(raw_opt: Option<String>) -> Option<String> {
    let mut raw = raw_opt?.trim().to_owned();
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
        // Discover skill paths declared by pure-Rust `tofu-plugin.toml` manifests.
        for plugins_parent in ["plugins", ".tofu/plugins"] {
            let parent = root_path.join(plugins_parent);
            let Ok(entries) = fs::read_dir(&parent) else {
                continue;
            };
            for entry in entries.flatten() {
                let plugin_dir = entry.path();
                let manifest_file =
                    plugin_dir.join(tofu_contracts::plugin_manifest::PLUGIN_MANIFEST_FILENAME);
                let Ok(text) = read_regular_nofollow_to_string_bounded(
                    &manifest_file,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                ) else {
                    continue;
                };
                let Ok(manifest) =
                    toml::from_str::<tofu_contracts::plugin_manifest::PluginManifest>(&text)
                else {
                    continue;
                };
                if manifest.validate().is_err() {
                    continue;
                }
                if let Some(skills) = manifest.skills {
                    let plugin_real = resolve_realpath_lossy(&plugin_dir);
                    for rel in skills.paths {
                        let candidate = plugin_dir.join(&rel);
                        let cand_real = resolve_realpath_lossy(&candidate);
                        if cand_real.starts_with(&plugin_real) && cand_real.starts_with(&root_real)
                        {
                            out.push((candidate, "project"));
                        }
                    }
                }
            }
        }
    }
    out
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
    let raw_project_path = query_param(query, "project_path");
    let scope_filter = query_param(query, "scope").unwrap_or_else(|| "all".to_owned());
    let include_shadowed = query_param(query, "include_shadowed").as_deref() == Some("1");
    let data_dir = routes.data_dir();

    let Some(payload) = crate::spawn_blocking(move || {
        let project_path_clone = decode_proxy_path_raw(raw_project_path);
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
    let raw_project_path = query_param(query, "project_path");
    let data_dir = routes.data_dir();

    let Some(payload) = crate::spawn_blocking(move || {
        let project_path = decode_proxy_path_raw(raw_project_path);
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
    let raw_project_path = query_param(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        NotFound(&'static str),
        Fallback,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = decode_proxy_path_raw(raw_project_path);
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
    let raw_project_path = query_param(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = decode_proxy_path_raw(raw_project_path);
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
    let raw_project_path = query_param(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Deleted,
        NotFound,
        Fallback,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = decode_proxy_path_raw(raw_project_path);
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
            Some(target) if Path::new(target).is_absolute() => Some(target.to_owned()),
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

    let raw_project_path = query_param(query, "project_path");
    let skill_ref = query_param(query, "skill_ref").filter(|s| !s.is_empty());
    let data_dir = routes.data_dir();
    let sid = skill_id.to_owned();

    enum Outcome {
        Ok(Value),
        BadRequest(String),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        if let Some(ref target) = target_project_path {
            if !Path::new(target).is_dir() {
                return Outcome::BadRequest(
                    "Select an existing absolute project directory".to_owned(),
                );
            }
        }
        let project_path = decode_proxy_path_raw(raw_project_path);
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
    let data_dir = routes.data_dir();
    let bytes = file_part.data.clone();
    Some(
        match crate::spawn_blocking(move || install_zip::install(&data_dir, owner, bytes)).await {
            Ok(Ok(result)) => v4_json_response(method, StatusCode::CREATED, &result, request_id),
            Ok(Err(install_zip::Error::Invalid(detail))) => {
                v4_bad_request(method, &detail, path, request_id)
            }
            Ok(Err(install_zip::Error::Unavailable)) | Err(_) => unavailable(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_MANIFEST: &str = r#"[plugin]
id = "demo-plugin"
name = "Demo Plugin"
version = "0.1.0"
api_version = 1

[skills]
paths = ["skills"]
"#;

    #[test]
    fn skill_scan_dirs_rejects_symlink_and_oversized_plugin_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();

        let normal_proj = tmp.path().join("normal");
        let normal_plugin = normal_proj.join("plugins/demo");
        fs::create_dir_all(normal_plugin.join("skills")).unwrap();
        let normal_manifest =
            normal_plugin.join(tofu_contracts::plugin_manifest::PLUGIN_MANIFEST_FILENAME);
        fs::write(&normal_manifest, VALID_MANIFEST).unwrap();
        let dirs = skill_scan_dirs(&data, normal_proj.to_str(), 1);
        assert!(dirs.iter().any(|(p, _)| p == &normal_plugin.join("skills")));

        let big_proj = tmp.path().join("big");
        let big_plugin = big_proj.join("plugins/demo");
        fs::create_dir_all(big_plugin.join("skills")).unwrap();
        fs::write(
            big_plugin.join(tofu_contracts::plugin_manifest::PLUGIN_MANIFEST_FILENAME),
            format!(
                "{VALID_MANIFEST}\n# {}\n",
                "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1)
            ),
        )
        .unwrap();
        let big_dirs = skill_scan_dirs(&data, big_proj.to_str(), 1);
        assert!(!big_dirs
            .iter()
            .any(|(p, _)| p == &big_plugin.join("skills")));

        #[cfg(unix)]
        {
            let link_proj = tmp.path().join("link");
            let link_plugin = link_proj.join("plugins/demo");
            fs::create_dir_all(link_plugin.join("skills")).unwrap();
            std::os::unix::fs::symlink(
                &normal_manifest,
                link_plugin.join(tofu_contracts::plugin_manifest::PLUGIN_MANIFEST_FILENAME),
            )
            .unwrap();
            let link_dirs = skill_scan_dirs(&data, link_proj.to_str(), 1);
            assert!(!link_dirs
                .iter()
                .any(|(p, _)| p == &link_plugin.join("skills")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn skill_scan_dirs_rejects_fifo_plugin_manifest_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let proj = tmp.path().join("fifo");
        let plugin = proj.join("plugins/demo");
        fs::create_dir_all(plugin.join("skills")).unwrap();
        let fifo = plugin.join(tofu_contracts::plugin_manifest::PLUGIN_MANIFEST_FILENAME);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let data_bg = data.clone();
        let proj_bg = proj.clone();
        let expected_skills = plugin.join("skills");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dirs = skill_scan_dirs(&data_bg, proj_bg.to_str(), 1);
            let _ = tx.send(!dirs.iter().any(|(p, _)| p == &expected_skills));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(skipped) => assert!(skipped, "FIFO plugin manifest must be rejected"),
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("skill_scan_dirs blocked on FIFO plugin manifest");
            }
        }
    }
}
