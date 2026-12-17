//! Filesystem skill package discovery, sidecar parsing, file listing, and toggle/copy helpers.

use super::vault::vault_has_env;
use super::{
    owner_global_skills_dir, resolve_realpath_lossy, server_global_skills_dir, skill_scan_dirs,
    CONFIG_EXTS, DOC_EXTS, MANIFEST_MAX_DIRECTORIES, MANIFEST_MAX_FILES,
    MANIFEST_MAX_SCANNED_ENTRIES, PERSONAL_USER_ID, SCRIPT_EXTS, SKILL_MD_MAX_BYTES,
    SKILL_ROOT_MAX_PACKAGES, SKILL_ROOT_MAX_SCANNED_ENTRIES,
};
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded, BoundedReadError,
};
use crate::routes::memory::{
    coerce_str_list, parse_frontmatter, py_title_case, run_storage_migrations, value_as_py_str,
    which_binary, write_text_file_atomic,
};
use crate::routes::{sha256_hex, sort_json_value};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const PACKAGE_SIDECAR_MAX_BYTES: usize = 4_096;

pub(super) enum SkillReadOutcome {
    Ok(Map<String, Value>),
    Skip,
}

fn read_package_sidecars(package_dir: &Path) -> (String, Option<Map<String, Value>>) {
    let mut catalog_id = String::new();
    let marker = package_dir.join(".catalog_id");
    if let Ok(raw) = read_regular_nofollow_to_string_bounded(&marker, PACKAGE_SIDECAR_MAX_BYTES) {
        let trimmed = raw.trim();
        if trimmed.chars().count() <= 128 {
            catalog_id = trimmed.to_owned();
        }
    }
    let mut origin = None;
    let origin_path = package_dir.join(".skill-origin.json");
    if let Ok(raw) =
        read_regular_nofollow_to_string_bounded(&origin_path, PACKAGE_SIDECAR_MAX_BYTES)
    {
        if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&raw) {
            origin = Some(parsed);
        }
    }
    (catalog_id, origin)
}

pub(super) fn read_skill_package_record(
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
pub(super) enum SkillMetadataRead {
    Standard,
    MemoryToggle,
}

pub(super) fn read_skill_package_record_with_metadata(
    data_dir: &Path,
    skill_md: &Path,
    scope: &str,
    package_dir: &Path,
    skill_id: &str,
    owner_user_id: i64,
    metadata: SkillMetadataRead,
) -> SkillReadOutcome {
    let Ok(text) = read_regular_nofollow_to_string_bounded(skill_md, SKILL_MD_MAX_BYTES as usize)
    else {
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
        if fs::symlink_metadata(&agents)
            .is_ok_and(|entry| !entry.file_type().is_symlink() && entry.is_dir())
        {
            match read_regular_nofollow_to_string_bounded(&sidecar, SKILL_MD_MAX_BYTES as usize) {
                Ok(raw) => {
                    if let Some(policy) = tofu_memory::frontmatter::parse_openai_yaml_policy(&raw) {
                        meta.insert("allow_implicit_invocation".to_owned(), Value::Bool(policy));
                    }
                }
                Err(
                    BoundedReadError::NotFound
                    | BoundedReadError::Symlink
                    | BoundedReadError::NotRegularFile,
                ) => {}
                Err(_) => return SkillReadOutcome::Skip,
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

pub(super) fn scan_skills(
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

pub(super) fn find_skill(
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

pub(super) fn list_skill_files(package_dir: &Path) -> Vec<Value> {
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

pub(super) use tofu_contracts::py_compat::py_truthy;

fn write_text_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    write_text_file_atomic(path, content, true)
}

pub(crate) enum SkillToggleError {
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

pub(crate) fn toggle_memory_skill_package(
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

pub(super) fn toggle_skill_record(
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
    let text = read_regular_nofollow_to_string_bounded(filepath, SKILL_MD_MAX_BYTES as usize)
        .map_err(|error| match error {
            BoundedReadError::NotFound
            | BoundedReadError::Symlink
            | BoundedReadError::NotRegularFile => SkillToggleError::NotFound,
            BoundedReadError::TooLarge { .. } => SkillToggleError::Unavailable,
            BoundedReadError::Io(err) => SkillToggleError::Io(err),
        })?;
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

fn copy_regular_file_exclusive(source: &Path, target: &Path) -> std::io::Result<()> {
    let mut reader = open_regular_nofollow(source).map_err(|err| match err {
        BoundedReadError::NotFound => {
            std::io::Error::new(std::io::ErrorKind::NotFound, err.to_string())
        }
        BoundedReadError::Symlink | BoundedReadError::NotRegularFile => {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string())
        }
        BoundedReadError::TooLarge { .. } => {
            std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
        }
        BoundedReadError::Io(io_err) => io_err,
    })?;
    #[cfg(unix)]
    let mut writer = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            target,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    if let Err(err) = std::io::copy(&mut reader, &mut writer) {
        drop(writer);
        let _ = fs::remove_file(target);
        return Err(err);
    }
    Ok(())
}

pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_type = fs::symlink_metadata(src)?.file_type();
    if src_type.is_symlink() || !src_type.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to copy symlink or non-directory skill package root",
        ));
    }
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let source = entry.path();
        let target = dst.join(entry.file_name());
        let file_type = fs::symlink_metadata(&source)?.file_type();
        if file_type.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to copy symlink in skill package",
            ));
        }
        if file_type.is_dir() {
            copy_dir_recursive(&source, &target)?;
        } else if !file_type.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to copy non-regular file in skill package",
            ));
        } else {
            copy_regular_file_exclusive(&source, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn assert_nonblocking_fifo<F>(fifo: &Path, label: &str, f: F)
    where
        F: FnOnce() -> bool + Send + 'static,
    {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let status = std::process::Command::new("mkfifo")
            .arg(fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed for {label}");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(passed) => assert!(passed, "{label} did not reject FIFO as expected"),
            Err(_) => {
                let _ = open(
                    fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[test]
    fn sidecars_reject_symlink_oversized_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        let real_cat = tmp.path().join("real_cat");
        fs::write(&real_cat, "cat-42\n").unwrap();
        let real_origin = tmp.path().join("real_origin.json");
        fs::write(&real_origin, r#"{"source_registry":"hub"}"#).unwrap();

        fs::copy(&real_cat, pkg.join(".catalog_id")).unwrap();
        fs::copy(&real_origin, pkg.join(".skill-origin.json")).unwrap();
        let (cid, origin) = read_package_sidecars(&pkg);
        assert_eq!(cid, "cat-42");
        assert_eq!(
            origin
                .as_ref()
                .and_then(|o| o.get("source_registry"))
                .and_then(Value::as_str),
            Some("hub")
        );

        let big_pkg = tmp.path().join("big_pkg");
        fs::create_dir_all(&big_pkg).unwrap();
        fs::write(
            big_pkg.join(".catalog_id"),
            format!("{}cat-42", " ".repeat(4_097)),
        )
        .unwrap();
        let o_prefix = r#"{"source_registry":"hub","pad":""#;
        let o_suffix = r#""}"#;
        fs::write(
            big_pkg.join(".skill-origin.json"),
            format!(
                "{o_prefix}{}{o_suffix}",
                "a".repeat(4_097 - o_prefix.len() - o_suffix.len())
            ),
        )
        .unwrap();
        assert_eq!(read_package_sidecars(&big_pkg), (String::new(), None));

        #[cfg(unix)]
        {
            let link_pkg = tmp.path().join("link_pkg");
            fs::create_dir_all(&link_pkg).unwrap();
            std::os::unix::fs::symlink(&real_cat, link_pkg.join(".catalog_id")).unwrap();
            std::os::unix::fs::symlink(&real_origin, link_pkg.join(".skill-origin.json")).unwrap();
            assert_eq!(read_package_sidecars(&link_pkg), (String::new(), None));

            let fifo_pkg = tmp.path().join("fifo_pkg");
            fs::create_dir_all(&fifo_pkg).unwrap();
            let fifo_cat = fifo_pkg.join(".catalog_id");
            let pkg_bg = fifo_pkg.clone();
            assert_nonblocking_fifo(&fifo_cat, "sidecar .catalog_id", move || {
                read_package_sidecars(&pkg_bg).0.is_empty()
            });
            fs::remove_file(&fifo_cat).unwrap();
            let fifo_origin = fifo_pkg.join(".skill-origin.json");
            let pkg_bg = fifo_pkg.clone();
            assert_nonblocking_fifo(&fifo_origin, "sidecar .skill-origin.json", move || {
                read_package_sidecars(&pkg_bg).1.is_none()
            });
        }
    }

    #[test]
    fn skill_record_and_openai_yaml_reject_symlink_oversized_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let valid_md = "---\nname: Demo\nenabled: true\n---\n\nbody\n";
        let valid_yaml = "policy:\n  allow_implicit_invocation: false\n";

        let pkg = tmp.path().join("pkg");
        fs::create_dir_all(pkg.join("agents")).unwrap();
        let md = pkg.join("SKILL.md");
        fs::write(&md, valid_md).unwrap();
        let yaml = pkg.join("agents/openai.yaml");
        fs::write(&yaml, valid_yaml).unwrap();
        let SkillReadOutcome::Ok(rec) =
            read_skill_package_record(&data, &md, "project", &pkg, "demo", 1)
        else {
            panic!("valid skill package should load");
        };
        assert_eq!(
            rec.get("allow_implicit_invocation"),
            Some(&Value::Bool(false))
        );

        let big_pkg = tmp.path().join("big_md");
        fs::create_dir_all(&big_pkg).unwrap();
        let big_md = big_pkg.join("SKILL.md");
        fs::write(
            &big_md,
            format!("{valid_md}{}", "x".repeat(SKILL_MD_MAX_BYTES as usize + 1)),
        )
        .unwrap();
        assert!(matches!(
            read_skill_package_record(&data, &big_md, "project", &big_pkg, "demo", 1),
            SkillReadOutcome::Skip
        ));

        let big_yaml_pkg = tmp.path().join("big_yaml");
        fs::create_dir_all(big_yaml_pkg.join("agents")).unwrap();
        let by_md = big_yaml_pkg.join("SKILL.md");
        fs::write(&by_md, valid_md).unwrap();
        fs::write(
            big_yaml_pkg.join("agents/openai.yaml"),
            format!(
                "{valid_yaml}{}",
                " ".repeat(SKILL_MD_MAX_BYTES as usize + 1)
            ),
        )
        .unwrap();
        assert!(matches!(
            read_skill_package_record(&data, &by_md, "project", &big_yaml_pkg, "demo", 1),
            SkillReadOutcome::Skip
        ));

        #[cfg(unix)]
        {
            let link_md = tmp.path().join("SKILL-link.md");
            std::os::unix::fs::symlink(&md, &link_md).unwrap();
            assert!(matches!(
                read_skill_package_record(&data, &link_md, "project", &pkg, "demo", 1),
                SkillReadOutcome::Skip
            ));

            let link_yaml_pkg = tmp.path().join("link_yaml");
            fs::create_dir_all(link_yaml_pkg.join("agents")).unwrap();
            let ly_md = link_yaml_pkg.join("SKILL.md");
            fs::write(&ly_md, valid_md).unwrap();
            std::os::unix::fs::symlink(&yaml, link_yaml_pkg.join("agents/openai.yaml")).unwrap();
            let SkillReadOutcome::Ok(rec) =
                read_skill_package_record(&data, &ly_md, "project", &link_yaml_pkg, "demo", 1)
            else {
                panic!("symlinked openai.yaml must be ignored rather than followed");
            };
            assert_eq!(
                rec.get("allow_implicit_invocation"),
                Some(&Value::Bool(true))
            );

            let fifo_md = tmp.path().join("SKILL.fifo");
            let data_bg = data.clone();
            let pkg_bg = pkg.clone();
            let fifo_bg = fifo_md.clone();
            assert_nonblocking_fifo(&fifo_md, "SKILL.md", move || {
                matches!(
                    read_skill_package_record(&data_bg, &fifo_bg, "project", &pkg_bg, "demo", 1),
                    SkillReadOutcome::Skip
                )
            });

            let fifo_yaml_pkg = tmp.path().join("fifo_yaml");
            fs::create_dir_all(fifo_yaml_pkg.join("agents")).unwrap();
            let fy_md = fifo_yaml_pkg.join("SKILL.md");
            fs::write(&fy_md, valid_md).unwrap();
            let fifo_yaml = fifo_yaml_pkg.join("agents/openai.yaml");
            let data_bg = data.clone();
            let pkg_bg = fifo_yaml_pkg.clone();
            assert_nonblocking_fifo(&fifo_yaml, "agents/openai.yaml", move || {
                matches!(
                    read_skill_package_record(&data_bg, &fy_md, "project", &pkg_bg, "demo", 1),
                    SkillReadOutcome::Ok(rec)
                        if rec.get("allow_implicit_invocation") == Some(&Value::Bool(true))
                )
            });
        }
    }

    #[test]
    fn write_text_atomic_and_toggle_enforce_mode_cleanup_and_nofollow() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("SKILL.md");
        write_text_atomic(&target, "hello\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "write_text_atomic must use mode 0600");
        }

        let fail_dir = tmp.path().join("fail");
        let occupied = fail_dir.join("occupied");
        fs::create_dir_all(&occupied).unwrap();
        assert!(write_text_atomic(&occupied, "nope").is_err());
        let entries: Vec<String> = fs::read_dir(&fail_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["occupied".to_owned()]);

        let data = tmp.path().join("data");
        let pkg = tmp.path().join("pkg");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        let md = pkg.join("SKILL.md");
        fs::write(&md, "---\nname: Toggle\nenabled: true\n---\n\nbody\n").unwrap();
        let mut skill = Map::new();
        skill.insert("id".to_owned(), Value::String("toggle".to_owned()));
        skill.insert("enabled".to_owned(), Value::Bool(true));
        skill.insert("scope".to_owned(), Value::String("project".to_owned()));
        skill.insert(
            "filepath".to_owned(),
            Value::String(md.to_string_lossy().into_owned()),
        );
        skill.insert(
            "package_dir".to_owned(),
            Value::String(pkg.to_string_lossy().into_owned()),
        );
        let toggled =
            toggle_skill_record(&data, &skill, 1, Some(false), SkillMetadataRead::Standard)
                .ok()
                .expect("toggle succeeds");
        assert_eq!(toggled["enabled"], Value::Bool(false));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&md).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "toggled SKILL.md must stay 0600");
        }

        let big_md = pkg.join("BIG.md");
        fs::write(
            &big_md,
            format!(
                "---\nname: Big\n---\n{}",
                "x".repeat(SKILL_MD_MAX_BYTES as usize + 1)
            ),
        )
        .unwrap();
        skill.insert(
            "filepath".to_owned(),
            Value::String(big_md.to_string_lossy().into_owned()),
        );
        assert!(matches!(
            toggle_skill_record(&data, &skill, 1, None, SkillMetadataRead::Standard),
            Err(SkillToggleError::Unavailable)
        ));

        #[cfg(unix)]
        {
            let link_md = pkg.join("LINK.md");
            std::os::unix::fs::symlink(&md, &link_md).unwrap();
            skill.insert(
                "filepath".to_owned(),
                Value::String(link_md.to_string_lossy().into_owned()),
            );
            assert!(matches!(
                toggle_skill_record(&data, &skill, 1, None, SkillMetadataRead::Standard),
                Err(SkillToggleError::NotFound)
            ));

            let fifo_md = pkg.join("FIFO.md");
            let mut fifo_skill = skill.clone();
            fifo_skill.insert(
                "filepath".to_owned(),
                Value::String(fifo_md.to_string_lossy().into_owned()),
            );
            let data_bg = data.clone();
            assert_nonblocking_fifo(&fifo_md, "toggle_skill_record", move || {
                matches!(
                    toggle_skill_record(
                        &data_bg,
                        &fifo_skill,
                        1,
                        None,
                        SkillMetadataRead::Standard
                    ),
                    Err(SkillToggleError::NotFound)
                )
            });
        }
    }

    #[test]
    fn copy_dir_recursive_copies_regular_tree_and_rejects_symlinks_fifos_and_existing_dst() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("SKILL.md"), "root").unwrap();
        fs::write(src.join("nested/note.txt"), "leaf").unwrap();

        let dst = tmp.path().join("dst");
        copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("SKILL.md")).unwrap(), "root");
        assert_eq!(
            fs::read_to_string(dst.join("nested/note.txt")).unwrap(),
            "leaf"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(dst.join("SKILL.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "copied file must be created 0600");
        }

        let err = copy_dir_recursive(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        let err =
            copy_regular_file_exclusive(&src.join("SKILL.md"), &dst.join("SKILL.md")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        #[cfg(unix)]
        {
            let secret = tmp.path().join("secret.txt");
            fs::write(&secret, "top-secret").unwrap();

            let file_link_src = tmp.path().join("file_link_src");
            fs::create_dir_all(&file_link_src).unwrap();
            std::os::unix::fs::symlink(&secret, file_link_src.join("leak.txt")).unwrap();
            let err = copy_dir_recursive(&file_link_src, &tmp.path().join("out_fl")).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(!tmp.path().join("out_fl/leak.txt").exists());

            let ext_dir = tmp.path().join("ext_dir");
            fs::create_dir_all(&ext_dir).unwrap();
            fs::write(ext_dir.join("x.txt"), "x").unwrap();
            let dir_link_src = tmp.path().join("dir_link_src");
            fs::create_dir_all(&dir_link_src).unwrap();
            std::os::unix::fs::symlink(&ext_dir, dir_link_src.join("sub")).unwrap();
            let err = copy_dir_recursive(&dir_link_src, &tmp.path().join("out_dl")).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

            let root_link = tmp.path().join("root_link");
            std::os::unix::fs::symlink(&src, &root_link).unwrap();
            let err = copy_dir_recursive(&root_link, &tmp.path().join("out_rl")).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

            let dst_link = tmp.path().join("dst_link");
            std::os::unix::fs::symlink(&ext_dir, &dst_link).unwrap();
            let err = copy_dir_recursive(&src, &dst_link).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

            let fifo_src = tmp.path().join("fifo_src");
            fs::create_dir_all(&fifo_src).unwrap();
            let fifo = fifo_src.join("pipe");
            let fifo_dst = tmp.path().join("out_fifo");
            assert_nonblocking_fifo(&fifo, "copy_dir_recursive", move || {
                copy_dir_recursive(&fifo_src, &fifo_dst)
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::InvalidInput)
            });
        }
    }
}
