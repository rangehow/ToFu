//! Skill-package Fernet vault environment storage and `/api/v4/skills/{id}/env` handlers.

use super::discovery::find_skill;
use super::{decode_proxy_path_arg, PERSONAL_USER_ID};
use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::memory::coerce_str_list;
use crate::routes::{
    parse_json_body, query_param, require_owner_id, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) fn norm_skill_id_for_vault(skill_id: &str) -> String {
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

pub(super) fn vault_read_prefixes(skill_id: &str, owner_user_id: i64) -> Vec<String> {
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

struct VaultMeta {
    hint: String,
    has_ct: bool,
}

fn read_vault_entries(data_dir: &Path) -> BTreeMap<String, VaultMeta> {
    let doc = read_regular_nofollow_to_string_bounded(
        &vault_store_path(data_dir),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let Some(entries) = doc
        .as_ref()
        .and_then(|doc| doc.get("entries"))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    entries
        .iter()
        .map(|(name, row)| {
            let hint = row
                .get("hint")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("****")
                .to_owned();
            let has_ct = row
                .get("ct")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            (name.clone(), VaultMeta { hint, has_ct })
        })
        .collect()
}

fn vault_env_map(data_dir: &Path, skill_id: &str, owner_user_id: i64) -> BTreeMap<String, String> {
    let entries = read_vault_entries(data_dir);
    let mut out = BTreeMap::new();
    // Legacy first, owner-specific last so owner wins.
    for prefix in vault_read_prefixes(skill_id, owner_user_id)
        .into_iter()
        .rev()
    {
        for (name, meta) in entries.range(prefix.clone()..) {
            let Some(suffix) = name.strip_prefix(&prefix) else {
                break;
            };
            out.insert(suffix.to_ascii_uppercase(), meta.hint.clone());
        }
    }
    out
}

/// One lazy metadata snapshot per discovery pass. Never retain ciphertext.
pub(super) fn vault_env_lookup(
    data_dir: &Path,
    owner_user_id: i64,
) -> impl Fn(&str, &str) -> bool + '_ {
    let entries = std::cell::LazyCell::new(move || read_vault_entries(data_dir));
    move |skill_id, env_var| {
        let suffix = env_var.trim().to_ascii_lowercase();
        if suffix.is_empty() || !vault_key_path(data_dir).is_file() {
            return false;
        }
        vault_read_prefixes(skill_id, owner_user_id)
            .into_iter()
            .any(|prefix| {
                entries
                    .get(&(prefix + &suffix))
                    .is_some_and(|meta| meta.has_ct)
            })
    }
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
        let _ = std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(removed)
}

pub(super) fn clear_skill_vault_env(data_dir: &Path, skill_id: &str, owner_user_id: i64) {
    let prefixes = vault_read_prefixes(skill_id, owner_user_id);
    let to_remove: Vec<String> = read_vault_entries(data_dir)
        .into_keys()
        .filter(|name| prefixes.iter().any(|p| name.starts_with(p.as_str())))
        .collect();
    let _ = delete_vault_entries_for_names(data_dir, &to_remove);
}

pub(super) async fn handle_env_list(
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

    let Ok(outcome) = crate::spawn_blocking(move || {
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
                "hint": meta.map(String::as_str).unwrap_or(""),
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
                "hint": meta,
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

pub(super) async fn handle_env_put(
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
    let Some(skill_found) = crate::spawn_blocking(move || {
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

    let Ok(outcome) = crate::spawn_blocking(move || {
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
            Err(crate::routes::fernet::VaultError::BadInput(msg)) => Outcome::BadRequest(msg),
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

pub(super) async fn handle_env_delete(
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

    let Ok(outcome) = crate::spawn_blocking(move || {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn read_vault_entries_rejects_symlink_and_oversized_and_preserves_normal() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(data.join("config")).unwrap();
        assert!(read_vault_entries(&data).is_empty());

        let normal = vault_store_path(&data);
        std::fs::write(
            &normal,
            r#"{"version":1,"entries":{"skill.u1.demo.api_key":{"hint":"****1234","ct":"enc"}}}"#,
        )
        .unwrap();
        let entries = read_vault_entries(&data);
        assert_eq!(entries.len(), 1);
        let entry = &entries["skill.u1.demo.api_key"];
        assert_eq!(entry.hint, "****1234");
        assert!(entry.has_ct);

        let big_data = tmp.path().join("big");
        std::fs::create_dir_all(big_data.join("config")).unwrap();
        let prefix = r#"{"version":1,"entries":{"skill.u1.demo.api_key":{"hint":"****","ct":"enc"}},"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(
            vault_store_path(&big_data),
            format!("{prefix}{pad}{suffix}"),
        )
        .unwrap();
        assert!(
            read_vault_entries(&big_data).is_empty(),
            "oversized vault must be rejected"
        );

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            std::fs::create_dir_all(link_data.join("config")).unwrap();
            std::os::unix::fs::symlink(&normal, vault_store_path(&link_data)).unwrap();
            assert!(
                read_vault_entries(&link_data).is_empty(),
                "symlinked vault must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_vault_entries_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("fifo");
        std::fs::create_dir_all(data.join("config")).unwrap();
        let fifo = vault_store_path(&data);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let data_bg = data.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_vault_entries(&data_bg).is_empty());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(empty) => assert!(empty, "FIFO vault must be rejected"),
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("read_vault_entries blocked on FIFO");
            }
        }
    }

    #[test]
    fn discovery_reads_only_configured_names_in_the_owners_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("config")).unwrap();
        let store = vault_store_path(root);
        let entries = json!({"entries": {
            "skill.u1.pkg.token": {"ct":"set", "hint":"owner"},
            "skill.pkg.token": {"ct":"set", "hint":"legacy"},
            "skill.pkg.legacy": {"ct":"set"},
            "skill.u2.pkg.private": {"ct":"set"},
            "skill.u1.pkg.empty": {"ct":""}
        }});
        fs::write(&store, entries.to_string()).unwrap();
        assert!(!vault_env_lookup(root, PERSONAL_USER_ID)("pkg", "TOKEN"));
        fs::write(vault_key_path(root), "test key").unwrap();
        let personal = vault_env_lookup(root, PERSONAL_USER_ID);
        assert!(personal("Pkg", " TOKEN "));
        assert!(personal("pkg", "legacy"));
        assert!(!personal("pkg", "private"));
        assert!(!personal("pkg", "empty"));
        assert!(!personal("other", "TOKEN"));
        assert_eq!(
            vault_env_map(root, "pkg", PERSONAL_USER_ID)["TOKEN"],
            "owner"
        );
        let other = vault_env_lookup(root, 2);
        assert!(!other("pkg", "legacy"));
        assert!(other("pkg", "PRIVATE"));
        fs::remove_file(&store).unwrap();
        assert!(!vault_env_lookup(root, PERSONAL_USER_ID)("pkg", "TOKEN"));
    }
}
