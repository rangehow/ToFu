use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path};
use std::sync::{LazyLock, Mutex};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::redact::{all_secret_findings_slices, refusal_message};
use crate::storage::make_memory_id;

use super::markdown::{render_memory_card_markdown, render_rules_markdown, render_state_markdown};
use super::types::*;

pub(super) static WORKSPACE_LOCKS: LazyLock<Vec<Mutex<()>>> =
    LazyLock::new(|| (0..16).map(|_| Mutex::new(())).collect());

pub(crate) fn lock_shard_for(workspace: &Path) -> &'static Mutex<()> {
    let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let idx = (crc32fast::hash(canonical.to_string_lossy().as_bytes()) as usize) % 16;
    &WORKSPACE_LOCKS[idx]
}

pub use tofu_bytes_util::sha256_hex;

pub fn normalize_fingerprint_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub fn compute_source_fingerprint(namespace: &str, text: &str) -> String {
    let normalized = normalize_fingerprint_text(text);
    sha256_hex(format!("{namespace}:{normalized}").as_bytes())
}

pub fn validate_memory_item_id(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 192 {
        return Err(ProjectMemoryError::BadRequest(
            "memory id must be 1..=192 characters".into(),
        ));
    }
    let valid_first = trimmed
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let valid_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if !valid_first || !valid_chars || trimmed.contains("..") {
        return Err(ProjectMemoryError::BadRequest(format!(
            "invalid memory id {raw:?}: must match ^[a-z0-9][a-z0-9._-]{{0,191}}$ without '..'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_rule_key(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= MAX_RULE_KEY_CHARS
        && trimmed.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if !ok {
        return Err(ProjectMemoryError::BadRequest(format!(
            "invalid rule key {raw:?}: must match ^[a-z0-9_.-]{{1,64}}$"
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_relative_repo_path(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return Err(ProjectMemoryError::BadRequest(
            "related path must be 1..=1024 characters".into(),
        ));
    }
    let path = Path::new(&trimmed);
    if path.is_absolute() || trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err(ProjectMemoryError::BadRequest(format!(
            "related path {raw:?} must be project-relative, never an absolute host path"
        )));
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "related path {raw:?} cannot escape project root"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(ProjectMemoryError::BadRequest(
            "related path cannot be empty".into(),
        ));
    }
    Ok(parts.join("/"))
}

/// True when a project-relative path lives inside a generated build, log,
/// runtime data, dependency, VCS, or scratch tree rather than repository
/// source code. Shared between automated distillation (which must not anchor
/// rolling logs or compiled binaries) and hot-path staleness hydration (which
/// skips legacy non-source anchors so Turn startup never hashes build outputs).
pub fn is_non_source_artifact_path(raw: &str) -> bool {
    let norm = match normalize_relative_repo_path(raw) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mut parts = norm.split('/');
    let Some(first) = parts.next() else {
        return true;
    };
    if matches!(
        first,
        "target"
            | "logs"
            | "data"
            | "node_modules"
            | ".git"
            | ".tofu"
            | "dist"
            | "build"
            | "uploads"
            | ".venv"
            | "__pycache__"
            | ".cache"
    ) {
        return true;
    }
    if norm == "static/vite" || norm.starts_with("static/vite/") {
        return true;
    }
    for seg in parts {
        if matches!(
            seg,
            "target" | "node_modules" | ".git" | ".tofu" | "__pycache__"
        ) {
            return true;
        }
    }
    false
}

pub(crate) fn check_no_secrets(fields: &[(&str, &str)]) -> Result<(), ProjectMemoryError> {
    let findings = all_secret_findings_slices(fields);
    if !findings.is_empty() {
        return Err(ProjectMemoryError::SecretRefused(refusal_message(
            &findings,
        )));
    }
    Ok(())
}

pub(super) fn normalize_tags(tags: &[String]) -> Result<Vec<String>, ProjectMemoryError> {
    if tags.len() > MAX_TAGS {
        return Err(ProjectMemoryError::BadRequest(format!(
            "tags exceeds {MAX_TAGS} items"
        )));
    }
    let mut out = Vec::with_capacity(tags.len());
    let mut seen = HashSet::new();
    for raw in tags {
        let cleaned = raw.trim();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.chars().count() > MAX_TAG_CHARS
            || cleaned.contains('\n')
            || cleaned.contains(',')
        {
            return Err(ProjectMemoryError::BadRequest(format!(
                "invalid tag {raw:?}"
            )));
        }
        let lower = cleaned.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

pub(super) fn normalize_related_paths(paths: &[String]) -> Result<Vec<String>, ProjectMemoryError> {
    if paths.len() > MAX_RELATED_PATHS {
        return Err(ProjectMemoryError::BadRequest(format!(
            "related_paths exceeds {MAX_RELATED_PATHS} items"
        )));
    }
    let mut out = Vec::with_capacity(paths.len());
    let mut seen = HashSet::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rel = normalize_relative_repo_path(trimmed)?;
        if seen.insert(rel.clone()) {
            out.push(rel);
        }
    }
    Ok(out)
}

pub(super) fn derive_summary(explicit: Option<&str>, body: &str, title: &str) -> String {
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return truncate_chars_single_line(s, MAX_SUMMARY_CHARS);
    }
    for line in body.lines() {
        let cleaned = line.trim().trim_start_matches(['#', '-', '*', '>']).trim();
        if !cleaned.is_empty() {
            return truncate_chars_single_line(cleaned, 180);
        }
    }
    truncate_chars_single_line(title, 180)
}

pub(super) fn truncate_chars_single_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max_chars).collect()
}

pub(super) fn generate_item_id(
    kind: MemoryKind,
    title: &str,
    existing: &HashSet<String>,
) -> String {
    let base_slug = make_memory_id(title)
        .replace('_', "-")
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(56)
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    let slug = if base_slug.is_empty() {
        "entry".to_owned()
    } else {
        base_slug
    };
    let short_hash =
        &sha256_hex(format!("{}:{}:{}", kind.as_str(), title, Uuid::new_v4()).as_bytes())[..8];
    let candidate = format!("{}-{slug}-{short_hash}", kind.id_prefix());
    if !existing.contains(&candidate) {
        return candidate;
    }
    for n in 2..=9999 {
        let next = format!("{candidate}-{n}");
        if !existing.contains(&next) {
            return next;
        }
    }
    format!(
        "{}-{}",
        kind.id_prefix(),
        &Uuid::new_v4().simple().to_string()[..12]
    )
}

pub(super) fn clean_state_lines(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let cleaned = raw
            .trim()
            .trim_start_matches(['-', '*', '•'])
            .trim()
            .chars()
            .take(512)
            .collect::<String>();
        if !cleaned.is_empty() && seen.insert(cleaned.to_ascii_lowercase()) {
            out.push(cleaned);
        }
    }
    out
}

pub(super) fn compute_tree_digest(
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
    tombstones: &[TombstoneEntry],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(render_state_markdown(state).as_bytes());
    hasher.update(b"\n--RULES--\n");
    hasher.update(render_rules_markdown(rules).as_bytes());
    hasher.update(b"\n--ITEMS--\n");
    for item in items {
        hasher.update(item.id.as_bytes());
        hasher.update(b":");
        hasher.update(render_memory_card_markdown(item).as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"\n--TOMBS--\n");
    if let Ok(t_bytes) = serde_json::to_vec(tombstones) {
        hasher.update(&t_bytes);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
