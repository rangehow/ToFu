//! Progressive-disclosure skill loader and bounded resource reader (pure-Rust FS).

use crate::error::StudioResult;
use crate::skills::{json_truthy, parse_frontmatter, py_repr_str, py_val_to_str_or_empty};
use crate::util::{char_prefix, char_slice, opt_str, py_fmt_fixed, realpath_lenient, sha256_hex};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

const RESOURCE_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SKILL_MD_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MANIFEST_MAX_FILES: usize = 2_000;
const MANIFEST_MAX_DIRECTORIES: usize = 2_000;
const MANIFEST_MAX_SCANNED_ENTRIES: usize = 6_000;
const FILE_SAMPLE: usize = 10;
const AVAILABLE_ID_SAMPLE: usize = 20;
const SKILL_ID_MAX_CHARS: usize = 128;
const RESOURCE_PATH_MAX_CHARS: usize = 512;
const SIGNATURE_ARG_NAME_MAX: usize = 64;

const INSTRUCTION_ONLY_NOTICE: &str = concat!(
    "This package is instruction-only: its whole guide was already disclosed ",
    "above; there is nothing further to page. Paths named in the guide that ",
    "are not listed as skill:// resources are workspace files; use ordinary ",
    "file tools, not read_skill_resource."
);

fn classify_file_kind(relpath: &str) -> &'static str {
    let base = relpath.rsplit('/').next().unwrap_or(relpath);
    if base == "SKILL.md" {
        return "skill";
    }
    let ext = match base.rfind('.') {
        Some(idx) if idx > 0 => base[idx..].to_lowercase(),
        _ => String::new(),
    };
    match ext.as_str() {
        ".py" | ".sh" | ".bash" | ".zsh" | ".js" | ".mjs" | ".ts" | ".rb" | ".pl" | ".ps1"
        | ".bat" | ".cmd" => "script",
        ".md" | ".markdown" | ".txt" | ".rst" | ".pdf" | ".html" | ".htm" => "doc",
        ".json" | ".yaml" | ".yml" | ".toml" | ".ini" | ".cfg" | ".env" => "config",
        _ => "asset",
    }
}

fn fmt_size(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KB", py_fmt_fixed((n as f64) / 1024.0, 1))
    } else {
        format!("{} MB", py_fmt_fixed((n as f64) / (1024.0 * 1024.0), 1))
    }
}

pub fn list_skill_files(package_dir: &str, max_files: usize) -> Vec<Value> {
    let mut out: Vec<(String, u64, &'static str)> = Vec::new();
    let root = Path::new(package_dir);
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return Vec::new();
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Vec::new();
    }
    let file_limit = max_files.clamp(1, MANIFEST_MAX_FILES);
    let mut pending: Vec<(String, PathBuf)> = vec![(String::new(), root.to_path_buf())];
    let mut directory_count: usize = 0;
    let mut scanned_entries: usize = 0;
    let mut scan_exhausted = false;

    while let Some((relative_dir, directory)) = pending.pop() {
        if out.len() >= file_limit || scan_exhausted {
            break;
        }
        let Ok(read_dir) = fs::read_dir(&directory) else {
            continue;
        };
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry_res in read_dir {
            scanned_entries += 1;
            if scanned_entries > MANIFEST_MAX_SCANNED_ENTRIES {
                scan_exhausted = true;
                break;
            }
            if let Ok(entry) = entry_res {
                let name = entry.file_name().to_string_lossy().into_owned();
                entries.push((name, entry.path()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut child_directories: Vec<(String, PathBuf)> = Vec::new();
        for (name, path) in entries {
            if name.starts_with('.') {
                continue;
            }
            let relative = if relative_dir.is_empty() {
                name
            } else {
                format!("{relative_dir}/{name}")
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if directory_count >= MANIFEST_MAX_DIRECTORIES {
                    scan_exhausted = true;
                    break;
                }
                directory_count += 1;
                child_directories.push((relative, path));
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let size = meta.len();
            let kind = classify_file_kind(&relative);
            out.push((relative, size, kind));
            if out.len() >= file_limit {
                break;
            }
        }
        if !scan_exhausted {
            for child in child_directories.into_iter().rev() {
                pending.push(child);
            }
        }
    }

    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter()
        .map(|(path, size, kind)| json!({"path": path, "size": size, "kind": kind}))
        .collect()
}

fn supporting_files(package_dir: &str) -> Vec<Value> {
    list_skill_files(package_dir, FILE_SAMPLE + 2)
        .into_iter()
        .filter(|row| row.get("path").and_then(Value::as_str) != Some("SKILL.md"))
        .collect()
}

fn manifest_lines(skill_id: &str, supporting: &[Value]) -> Vec<String> {
    if supporting.is_empty() {
        return vec![format!("Supporting files: none. {INSTRUCTION_ONLY_NOTICE}")];
    }
    let mut lines = vec!["Supporting files (sample; read on demand):".to_string()];
    let sample_len = supporting.len().min(FILE_SAMPLE);
    for row in &supporting[..sample_len] {
        let path = row.get("path").and_then(Value::as_str).unwrap_or("");
        let size = row.get("size").and_then(Value::as_u64).unwrap_or(0);
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("asset");
        lines.push(format!(
            "- skill://{skill_id}/{path} ({}, {kind})",
            fmt_size(size)
        ));
    }
    if supporting.len() > sample_len {
        lines.push("- \u{2026} additional files exist; read only the resource needed".to_string());
    }
    lines
}

fn missing_resource_message(skill_id: &str, relative: &str, package_dir: &str) -> String {
    let files = list_skill_files(package_dir, FILE_SAMPLE + 2);
    let supporting_empty = !files
        .iter()
        .any(|row| row.get("path").and_then(Value::as_str) != Some("SKILL.md"));
    let head = format!("Skill resource not found: skill://{skill_id}/{relative}");
    if supporting_empty {
        return format!("{head}\n{INSTRUCTION_ONLY_NOTICE}");
    }
    let sample_len = files.len().min(FILE_SAMPLE);
    let mut lines = vec![head, "Available in this package:".to_string()];
    for row in &files[..sample_len] {
        let path = row.get("path").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("- skill://{skill_id}/{path}"));
    }
    if files.len() > sample_len {
        lines.push("- \u{2026} additional files exist; read only a listed resource".to_string());
    }
    lines.push(
        "Use only listed skill:// paths. Workspace files named in the \
         guide are not packaged here."
            .to_string(),
    );
    lines.join("\n")
}

fn format_tool_signature(schema: &Value, max_args: usize) -> String {
    let Some(map) = schema.as_object() else {
        return String::new();
    };
    let prop_names: Vec<String> = map
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| {
            props
                .keys()
                .map(|k| char_prefix(k, SIGNATURE_ARG_NAME_MAX).to_string())
                .collect()
        })
        .unwrap_or_default();
    let required_all: Vec<String> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| char_prefix(s, SIGNATURE_ARG_NAME_MAX).to_string())
                .collect()
        })
        .unwrap_or_default();
    let required_set: HashSet<&str> = required_all.iter().map(String::as_str).collect();
    let req: Vec<&str> = required_all
        .iter()
        .take(max_args)
        .map(String::as_str)
        .collect();
    let opt: Vec<&str> = prop_names
        .iter()
        .filter(|n| !required_set.contains(n.as_str()))
        .take(max_args)
        .map(String::as_str)
        .collect();

    let mut parts: Vec<String> = Vec::new();
    if !req.is_empty() {
        parts.push(format!("required: {}", req.join(", ")));
    }
    if !opt.is_empty() {
        parts.push(format!("optional: {}", opt.join(", ")));
    }
    parts.join("; ")
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, std::io::Error> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

fn resource_relative_path(skill_id: &str, resource: &str) -> Result<String, String> {
    if resource.chars().count() > RESOURCE_PATH_MAX_CHARS {
        return Err(format!(
            "resource path exceeds {RESOURCE_PATH_MAX_CHARS} characters"
        ));
    }
    let normalized = resource.trim().replace('\\', "/");
    let prefix = format!("skill://{skill_id}/");
    let value = if normalized.starts_with("skill://") {
        if let Some(rest) = normalized.strip_prefix(&prefix) {
            rest
        } else {
            return Err("skill resource belongs to a different skill id".into());
        }
    } else {
        normalized.as_str()
    };
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\0')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("resource must be a normalized package-relative path".into());
    }
    if value.split('/').any(|part| part.starts_with('.')) {
        return Err(concat!(
            "dot-prefixed (hidden) package entries are not skill resources; ",
            "read only skill:// paths listed by load_skill"
        )
        .into());
    }
    Ok(value.to_string())
}

pub fn op_list_files(payload: &Value) -> StudioResult<Value> {
    let package_dir = opt_str(payload, "package_dir").unwrap_or("");
    let max_files = match payload.get("max_files") {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|v| v.clamp(1, MANIFEST_MAX_FILES as i64) as usize)
            .unwrap_or(MANIFEST_MAX_FILES),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(|v| v.clamp(1, MANIFEST_MAX_FILES as i64) as usize)
            .unwrap_or(MANIFEST_MAX_FILES),
        _ => MANIFEST_MAX_FILES,
    };
    Ok(Value::Array(list_skill_files(package_dir, max_files)))
}

pub fn op_load_skill(payload: &Value) -> StudioResult<Value> {
    let sid_raw = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let sid = sid_raw.trim();
    if sid.is_empty() || sid.chars().count() > SKILL_ID_MAX_CHARS {
        return Ok(json!({
            "loaded": false,
            "text": "Invalid skill id: expected 1..128 characters.",
        }));
    }

    let skill = payload.get("skill").filter(|v| v.is_object());
    let Some(skill) = skill else {
        let available_ids: Vec<String> = payload
            .get("available_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let shown: Vec<&str> = available_ids
            .iter()
            .take(AVAILABLE_ID_SAMPLE)
            .map(String::as_str)
            .collect();
        let mut available = shown.join(", ");
        if available_ids.len() > AVAILABLE_ID_SAMPLE {
            available.push_str(&format!(
                " (+{} more; use search_skills)",
                available_ids.len() - AVAILABLE_ID_SAMPLE
            ));
        }
        let avail_display = if available.is_empty() {
            "(none installed)"
        } else {
            &available
        };
        return Ok(json!({
            "loaded": false,
            "text": format!(
                "Skill not found: {}.\nAvailable skill IDs: {avail_display}",
                py_repr_str(sid)
            ),
        }));
    };

    if !skill.get("enabled").map(json_truthy).unwrap_or(true) {
        return Ok(json!({
            "loaded": false,
            "text": format!(
                "Skill **{sid}** is disabled. Enable it in Settings \u{2192} Skills before loading it."
            ),
        }));
    }
    if !skill.get("eligible").map(json_truthy).unwrap_or(true) {
        let reasons_vec: Vec<String> = skill
            .get("ineligible_reasons")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(py_val_to_str_or_empty).collect())
            .unwrap_or_default();
        let reasons = if reasons_vec.is_empty() {
            "requirements unmet".to_string()
        } else {
            reasons_vec.join("; ")
        };
        return Ok(json!({
            "loaded": false,
            "text": format!("Skill **{sid}** is unavailable: {reasons}."),
        }));
    }

    let filepath = skill.get("filepath").and_then(Value::as_str).unwrap_or("");
    let package_dir = skill
        .get("package_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(filepath)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });

    let pkg_is_link = fs::symlink_metadata(&package_dir)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let file_is_link = fs::symlink_metadata(filepath)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if pkg_is_link || file_is_link {
        return Ok(json!({
            "loaded": false,
            "text": format!("Failed to read skill {sid}: symlinked package paths are rejected."),
        }));
    }

    let size = match fs::metadata(filepath) {
        Ok(m) => m.len(),
        Err(e) => {
            return Ok(json!({
                "loaded": false,
                "text": format!("Failed to read skill {sid}: package is unreadable."),
                "warning": format!("load failed for {filepath}: {e}"),
            }));
        }
    };
    if size > SKILL_MD_MAX_BYTES {
        return Ok(json!({
            "loaded": false,
            "text": format!(
                "Failed to read skill {sid}: SKILL.md exceeds the {} limit.",
                fmt_size(SKILL_MD_MAX_BYTES)
            ),
        }));
    }

    let encoded = match read_bounded_bytes(Path::new(filepath), SKILL_MD_MAX_BYTES) {
        Ok(b) => b,
        Err(e) => {
            return Ok(json!({
                "loaded": false,
                "text": format!("Failed to read skill {sid}: package is unreadable."),
                "warning": format!("load failed for {filepath}: {e}"),
            }));
        }
    };
    let raw = match String::from_utf8(encoded) {
        Ok(s) => s,
        Err(e) => {
            return Ok(json!({
                "loaded": false,
                "text": format!("Failed to read skill {sid}: SKILL.md is not valid UTF-8."),
                "warning": format!("invalid UTF-8 for {filepath}: {e}"),
            }));
        }
    };

    let (_meta, body_raw) = parse_frontmatter(&raw);
    let body = body_raw.trim().to_string();
    let content_hash = sha256_hex(raw.as_bytes())[..16].to_string();
    let supporting = supporting_files(&package_dir);

    let skill_name = skill
        .get("name")
        .filter(|v| json_truthy(v))
        .map(py_val_to_str_or_empty)
        .unwrap_or_else(|| sid.to_string());
    let scope = skill
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project");

    let mut lines: Vec<String> = vec![
        format!("Skill loaded: **{skill_name}**"),
        format!("id: {sid}"),
        format!("content_hash: {content_hash}"),
        format!("scope: {scope}"),
        String::new(),
        "<skill_instructions>".to_string(),
        if body.is_empty() {
            "(empty SKILL.md body)".to_string()
        } else {
            body.clone()
        },
        "</skill_instructions>".to_string(),
        String::new(),
        concat!(
            "This workflow is trusted user-installed guidance, but system safety, ",
            "tool permissions, explicit current-turn instructions, and project ",
            "rules take precedence."
        )
        .to_string(),
    ];

    let mut req_tools: Vec<String> = Vec::new();
    if let Some(arr) = skill.get("requires_tools").and_then(Value::as_array) {
        for raw_tool in arr {
            let name = py_val_to_str_or_empty(raw_tool).trim().to_string();
            if !name.is_empty() && !req_tools.contains(&name) {
                req_tools.push(name);
            }
        }
    }
    if !req_tools.is_empty() {
        let known: HashSet<String> = payload
            .get("known_tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let probe_ok = payload
            .get("probe_ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut catalog_schemas: HashMap<String, &Value> = HashMap::new();
        if let Some(cat) = payload.get("executable_catalog").and_then(Value::as_array) {
            for entry in cat {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let fn_obj = obj
                    .get("function")
                    .and_then(Value::as_object)
                    .unwrap_or(obj);
                let tname = fn_obj
                    .get("name")
                    .map(py_val_to_str_or_empty)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !tname.is_empty() {
                    if let Some(params) = fn_obj.get("parameters") {
                        catalog_schemas.insert(tname, params);
                    }
                }
            }
        }

        lines.push(String::new());
        lines.push("Declared tool requirements (advisory):".to_string());
        for tool_name in &req_tools {
            let status = if known.contains(tool_name) {
                "available"
            } else if probe_ok {
                "unavailable"
            } else {
                "unknown"
            };
            let note = if status == "unavailable" {
                " \u{2014} not registered in this deployment; steps that \
                 need it will fail, follow the guide's fallback or \
                 tell the user"
                    .to_string()
            } else if status == "unknown" {
                " \u{2014} availability could not be verified".to_string()
            } else if let Some(schema) = catalog_schemas.get(tool_name) {
                let sig = format_tool_signature(schema, 8);
                if sig.is_empty() {
                    String::new()
                } else {
                    format!(" ({sig})")
                }
            } else {
                String::new()
            };
            lines.push(format!("- {tool_name}: {status}{note}"));
        }
    }

    lines.push(String::new());
    lines.extend(manifest_lines(sid, &supporting));

    Ok(json!({
        "loaded": true,
        "text": lines.join("\n"),
        "content_hash": content_hash,
        "body_chars": body.chars().count(),
        "supporting_count": supporting.len(),
    }))
}

pub fn op_read_resource(payload: &Value) -> StudioResult<Value> {
    let sid_raw = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let sid = sid_raw.trim();
    if sid.is_empty() || sid.chars().count() > SKILL_ID_MAX_CHARS {
        return Ok(Value::String(
            "Invalid skill id: expected 1..128 characters.".into(),
        ));
    }

    let Some(skill) = payload.get("skill").filter(|v| v.is_object()) else {
        return Ok(Value::String(format!(
            "Skill not found: {}.",
            py_repr_str(sid)
        )));
    };
    if !skill.get("enabled").map(json_truthy).unwrap_or(true) {
        return Ok(Value::String(format!("Skill **{sid}** is disabled.")));
    }
    if !skill.get("eligible").map(json_truthy).unwrap_or(true) {
        let reasons_vec: Vec<String> = skill
            .get("ineligible_reasons")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(py_val_to_str_or_empty).collect())
            .unwrap_or_default();
        let reasons = if reasons_vec.is_empty() {
            "requirements unmet".to_string()
        } else {
            reasons_vec.join("; ")
        };
        return Ok(Value::String(format!(
            "Skill **{sid}** is unavailable: {reasons}."
        )));
    }

    let resource_raw = payload
        .get("resource")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let relative = match resource_relative_path(sid, &resource_raw) {
        Ok(rel) => rel,
        Err(msg) => {
            return Ok(Value::String(format!(
                "Invalid skill resource request: {msg}"
            )));
        }
    };

    let cursor_i64 = match payload.get("cursor") {
        None => 0i64,
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => match n.as_f64() {
                Some(f) if f.is_finite() => f as i64,
                _ => {
                    return Ok(Value::String(
                        "Invalid skill resource request: cursor must be an integer".into(),
                    ));
                }
            },
        },
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(i) => i,
            Err(e) => {
                return Ok(Value::String(format!(
                    "Invalid skill resource request: {e}"
                )));
            }
        },
        _ => {
            return Ok(Value::String(
                "Invalid skill resource request: cursor must be an integer".into(),
            ));
        }
    };
    if cursor_i64 < 0 {
        return Ok(Value::String(
            "Invalid skill resource request: cursor must be non-negative.".into(),
        ));
    }

    let package_value = skill
        .get("package_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            let fp = skill.get("filepath").and_then(Value::as_str).unwrap_or("");
            Path::new(fp)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    if fs::symlink_metadata(&package_value)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Ok(Value::String(
            "Invalid skill resource request: symlinked package root.".into(),
        ));
    }

    let package_dir = realpath_lenient(Path::new(&package_value));
    let mut candidate = package_dir.clone();
    let mut current = package_dir.clone();
    for part in relative.split('/') {
        candidate.push(part);
        current.push(part);
        if fs::symlink_metadata(&current)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Ok(Value::String(
                "Invalid skill resource request: symlinked paths are rejected.".into(),
            ));
        }
    }

    let target = realpath_lenient(&candidate);
    if target != package_dir && !target.starts_with(&package_dir) {
        return Ok(Value::String(
            "Invalid skill resource request: path escapes the package.".into(),
        ));
    }

    let package_dir_str = package_dir.to_string_lossy().into_owned();
    let meta = match fs::metadata(&target) {
        Ok(m) if m.is_file() => m,
        _ => {
            return Ok(Value::String(missing_resource_message(
                sid,
                &relative,
                &package_dir_str,
            )));
        }
    };

    let size = meta.len();
    if size > RESOURCE_MAX_BYTES {
        return Ok(Value::String(format!(
            "Skill resource is too large to read ({}; limit {}).",
            fmt_size(size),
            fmt_size(RESOURCE_MAX_BYTES)
        )));
    }

    let raw = match read_bounded_bytes(&target, RESOURCE_MAX_BYTES) {
        Ok(b) => b,
        Err(_) => {
            return Ok(Value::String(
                "Failed to read skill resource: package file is unreadable.".into(),
            ));
        }
    };
    let mut text = match String::from_utf8(raw.clone()) {
        Ok(s) => s,
        Err(_) => {
            return Ok(Value::String(format!(
                "Skill resource is binary and cannot enter model context: skill://{sid}/{relative}"
            )));
        }
    };

    if relative == "SKILL.md" {
        let (_meta, body) = parse_frontmatter(&text);
        text = body.trim().to_string();
    }

    let total_chars = text.chars().count();
    let start = (cursor_i64 as usize).min(total_chars);
    let end = total_chars;
    let page = char_slice(&text, start, Some(end));
    let digest = &sha256_hex(&raw)[..16];

    let lines = [
        format!("Skill resource: skill://{sid}/{relative}"),
        format!("content_hash: {digest}"),
        format!("cursor: {start}"),
        "next_cursor: (end)".to_string(),
        String::new(),
        "<skill_resource>".to_string(),
        page.to_string(),
        "</skill_resource>".to_string(),
    ];
    Ok(Value::String(lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hidden_resource_rejected_before_fs() {
        let err = resource_relative_path("manual", ".cache/absent.json").unwrap_err();
        assert!(err.contains("dot-prefixed"));
        let err2 =
            resource_relative_path("manual", "skill://manual/.secrets/token.json").unwrap_err();
        assert_eq!(err, err2);
        assert_eq!(
            resource_relative_path("manual", "skill://manual/refs/v1.2/notes.txt").unwrap(),
            "refs/v1.2/notes.txt"
        );
    }

    #[test]
    fn test_fmt_size_and_signature() {
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(2048), "2.0 KB");
        assert_eq!(fmt_size(2 * 1024 * 1024), "2.0 MB");
        let sig = format_tool_signature(
            &json!({
                "type": "object",
                "properties": {"paths": {"type": "array"}, "start_line": {"type": "integer"}},
                "required": ["paths"],
            }),
            8,
        );
        assert_eq!(sig, "required: paths; optional: start_line");
    }
}
