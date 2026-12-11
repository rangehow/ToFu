//! Filesystem skill package discovery, sidecar parsing, file listing, and toggle/copy helpers.

use super::vault::vault_has_env;
use super::{
    owner_global_skills_dir, resolve_realpath_lossy, server_global_skills_dir, skill_scan_dirs,
    CONFIG_EXTS, DOC_EXTS, MANIFEST_MAX_DIRECTORIES, MANIFEST_MAX_FILES,
    MANIFEST_MAX_SCANNED_ENTRIES, PERSONAL_USER_ID, SCRIPT_EXTS, SKILL_MD_MAX_BYTES,
    SKILL_ROOT_MAX_PACKAGES, SKILL_ROOT_MAX_SCANNED_ENTRIES,
};
use crate::routes::memory::{
    coerce_str_list, parse_frontmatter, py_title_case, run_storage_migrations, value_as_py_str,
    which_binary,
};
use crate::routes::{sha256_hex, sort_json_value};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(super) enum SkillReadOutcome {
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

pub(super) fn py_truthy(val: &Value) -> bool {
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

pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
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
