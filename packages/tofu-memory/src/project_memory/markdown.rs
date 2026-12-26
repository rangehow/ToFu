use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::frontmatter::parse_frontmatter;

use super::types::*;
use super::validation::*;

// ── Markdown Rendering & Parsing ─────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub(super) struct CardFrontmatter {
    schema: String,
    id: String,
    kind: MemoryKind,
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    summary: String,
    status: MemoryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status_reason: Option<String>,
    trust: TrustClass,
    review_state: ReviewState,
    visibility: Visibility,
    revision: u64,
    owner_locked: bool,
    created_at: String,
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invalidated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    related_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evidence: Vec<EvidenceAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_fingerprint: Option<String>,
    #[serde(default = "default_one")]
    recurrence_count: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    author_agent: String,
    updated_by: ActorClass,
}

#[derive(Serialize)]
struct CardFrontmatterRef<'a> {
    schema: &'static str,
    id: &'a str,
    kind: MemoryKind,
    title: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    summary: &'a str,
    status: MemoryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_reason: Option<&'a str>,
    trust: TrustClass,
    review_state: ReviewState,
    visibility: Visibility,
    revision: u64,
    owner_locked: bool,
    created_at: &'a str,
    updated_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    invalidated_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    related_paths: &'a [String],
    #[serde(skip_serializing_if = "<[EvidenceAnchor]>::is_empty")]
    evidence: &'a [EvidenceAnchor],
    #[serde(skip_serializing_if = "Option::is_none")]
    source_fingerprint: Option<&'a str>,
    recurrence_count: u64,
    #[serde(skip_serializing_if = "str::is_empty")]
    author_agent: &'a str,
    updated_by: ActorClass,
}

pub fn render_memory_card_markdown(item: &ProjectMemoryItem) -> String {
    let fm = CardFrontmatterRef {
        schema: PROJECT_MEMORY_SCHEMA,
        id: &item.id,
        kind: item.kind,
        title: &item.title,
        summary: &item.summary,
        status: item.status,
        status_reason: item.status_reason.as_deref(),
        trust: item.trust,
        review_state: item.review_state,
        visibility: item.visibility,
        revision: item.revision,
        owner_locked: item.owner_locked,
        created_at: &item.created_at,
        updated_at: &item.updated_at,
        valid_from: item.valid_from.as_deref(),
        invalidated_at: item.invalidated_at.as_deref(),
        superseded_by: item.superseded_by.as_deref(),
        tags: &item.tags,
        related_paths: &item.related_paths,
        evidence: &item.evidence,
        source_fingerprint: item.source_fingerprint.as_deref(),
        recurrence_count: item.recurrence_count,
        author_agent: &item.author_agent,
        updated_by: item.updated_by,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    format!("---\n{yaml_trimmed}\n---\n\n{}\n", item.body.trim())
}

/// Parse a `.tofu/memory/<kind>/<id>.md` file.
/// Tolerates hand-authored or external-agent-authored Markdown files with minimal or missing frontmatter.
pub fn parse_memory_card_markdown(
    fallback_id: &str,
    fallback_kind: MemoryKind,
    raw: &str,
) -> ProjectMemoryItem {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<CardFrontmatter>(yaml) {
            return ProjectMemoryItem {
                schema: PROJECT_MEMORY_SCHEMA.to_owned(),
                id: if fm.id.trim().is_empty() {
                    fallback_id.to_owned()
                } else {
                    fm.id
                },
                kind: fm.kind,
                title: fm.title,
                summary: if fm.summary.is_empty() {
                    derive_summary(None, body, fallback_id)
                } else {
                    fm.summary
                },
                status: fm.status,
                status_reason: fm.status_reason,
                trust: fm.trust,
                review_state: fm.review_state,
                visibility: fm.visibility,
                revision: fm.revision.max(1),
                owner_locked: fm.owner_locked,
                created_at: fm.created_at,
                updated_at: fm.updated_at,
                valid_from: fm.valid_from,
                invalidated_at: fm.invalidated_at,
                superseded_by: fm.superseded_by,
                tags: fm.tags,
                related_paths: fm.related_paths,
                evidence: fm.evidence,
                source_fingerprint: fm.source_fingerprint,
                recurrence_count: fm.recurrence_count.max(1),
                author_agent: fm.author_agent,
                updated_by: fm.updated_by,
                body: body.trim().to_owned(),
            };
        }
    }

    // Fallback parser for human/external-agent edited Markdown files with lightweight frontmatter.
    let (meta, legacy_body) = parse_frontmatter(raw);
    let title = meta
        .get("title")
        .or_else(|| meta.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            legacy_body
                .lines()
                .find_map(|line| line.trim().strip_prefix("# ").map(|s| s.trim().to_owned()))
        })
        .unwrap_or_else(|| fallback_id.replace(['-', '_'], " "));
    let kind = meta
        .get("kind")
        .and_then(Value::as_str)
        .and_then(MemoryKind::parse)
        .unwrap_or(fallback_kind);
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .and_then(MemoryStatus::parse)
        .unwrap_or(MemoryStatus::Active);
    let trust = meta
        .get("trust")
        .and_then(Value::as_str)
        .and_then(TrustClass::parse)
        .unwrap_or(TrustClass::Inferred);
    let review_state = meta
        .get("review_state")
        .and_then(Value::as_str)
        .and_then(ReviewState::parse)
        .unwrap_or(ReviewState::Confirmed);
    let tags = meta
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let related_paths = meta
        .get("related_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(|p| normalize_relative_repo_path(p).ok())
                .collect()
        })
        .unwrap_or_default();
    let summary = meta
        .get("summary")
        .or_else(|| meta.get("description"))
        .and_then(Value::as_str)
        .map(|s| derive_summary(Some(s), &legacy_body, &title))
        .unwrap_or_else(|| derive_summary(None, &legacy_body, &title));
    let created_at = meta
        .get("created_at")
        .or_else(|| meta.get("created"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let updated_at = meta
        .get("updated_at")
        .or_else(|| meta.get("updated"))
        .and_then(Value::as_str)
        .unwrap_or(&created_at)
        .to_owned();
    ProjectMemoryItem {
        schema: PROJECT_MEMORY_SCHEMA.to_owned(),
        id: fallback_id.to_owned(),
        kind,
        title,
        summary,
        status,
        status_reason: meta
            .get("status_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        trust,
        review_state,
        visibility: Visibility::RepoShared,
        revision: meta
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1),
        owner_locked: meta
            .get("owner_locked")
            .and_then(Value::as_bool)
            .unwrap_or(trust == TrustClass::OwnerStated),
        created_at,
        updated_at,
        valid_from: None,
        invalidated_at: meta
            .get("invalidated_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        superseded_by: meta
            .get("superseded_by")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tags,
        related_paths,
        evidence: Vec::new(),
        source_fingerprint: meta
            .get("source_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_owned),
        recurrence_count: meta
            .get("recurrence_count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1),
        author_agent: meta
            .get("author_agent")
            .and_then(Value::as_str)
            .unwrap_or("external")
            .to_owned(),
        updated_by: meta
            .get("updated_by")
            .and_then(Value::as_str)
            .and_then(ActorClass::parse)
            .unwrap_or(ActorClass::ExternalAgent),
        body: legacy_body.trim().to_owned(),
    }
}

pub(super) fn split_yaml_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (None, trimmed);
    };
    if let Some(pos) = rest.find("\n---\n") {
        return (Some(&rest[..pos]), &rest[pos + 5..]);
    }
    if let Some(pos) = rest.find("\r\n---\r\n") {
        return (Some(&rest[..pos]), &rest[pos + 7..]);
    }
    if let Some(pos) = rest.find("\n---") {
        let after = &rest[pos + 4..];
        if after.trim().is_empty() {
            return (Some(&rest[..pos]), "");
        }
    }
    (None, trimmed)
}

#[derive(Serialize, Deserialize)]
pub(super) struct StateFrontmatter {
    schema: String,
    revision: u64,
    updated_at: String,
    updated_by: ActorClass,
}

#[derive(Serialize)]
struct StateFrontmatterRef<'a> {
    schema: &'static str,
    revision: u64,
    updated_at: &'a str,
    updated_by: ActorClass,
}

const CANONICAL_STATE_SECTIONS: &[&str] = &[
    "Objective",
    "Active Focus",
    "Open Threads",
    "Blockers",
    "Recent Milestones",
    "Recent Compaction Snapshot",
];

fn escape_canonical_state_headings(text: &str) -> String {
    text.lines()
        .map(|line| {
            if let Some(h) = line.trim().strip_prefix("## ") {
                if CANONICAL_STATE_SECTIONS.contains(&h.trim()) {
                    return format!("### {}", h.trim());
                }
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn render_state_markdown(state: &ProjectStateDoc) -> String {
    let fm = StateFrontmatterRef {
        schema: "tofu.project_memory.state.v1",
        revision: state.revision,
        updated_at: &state.updated_at,
        updated_by: state.updated_by,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    let mut out = format!("---\n{yaml_trimmed}\n---\n\n# Project State & Handoff\n\n");
    out.push_str("## Objective\n");
    if state.objective.trim().is_empty() {
        out.push_str("_Not set yet._\n\n");
    } else {
        out.push_str(&escape_canonical_state_headings(state.objective.trim()));
        out.push_str("\n\n");
    }
    push_md_list(&mut out, "Active Focus", &state.active_focus);
    push_md_list(&mut out, "Open Threads", &state.open_threads);
    push_md_list(&mut out, "Blockers", &state.blockers);
    push_md_list(&mut out, "Recent Milestones", &state.recent_milestones);
    out.push_str("## Recent Compaction Snapshot\n");
    if state.compaction_snapshot.trim().is_empty() {
        out.push_str("_None yet._\n");
    } else {
        out.push_str(&escape_canonical_state_headings(
            state.compaction_snapshot.trim(),
        ));
        out.push('\n');
    }
    out
}

pub(super) fn push_md_list(out: &mut String, heading: &str, items: &[String]) {
    out.push_str("## ");
    out.push_str(heading);
    out.push('\n');
    if items.is_empty() {
        out.push_str("_None._\n\n");
        return;
    }
    for item in items {
        out.push_str("- ");
        out.push_str(item.trim());
        out.push('\n');
    }
    out.push('\n');
}

pub fn parse_state_markdown(raw: &str) -> ProjectStateDoc {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    let mut doc = ProjectStateDoc::default();
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<StateFrontmatter>(yaml) {
            doc.revision = fm.revision;
            doc.updated_at = fm.updated_at;
            doc.updated_by = fm.updated_by;
        }
    }
    let mut section = "";
    let mut objective_lines = Vec::new();
    let mut compaction_lines = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(h) = trimmed.strip_prefix("## ") {
            let heading = h.trim();
            if CANONICAL_STATE_SECTIONS.contains(&heading) {
                section = heading;
                continue;
            }
        }
        if section.is_empty() && trimmed.starts_with("# ") {
            continue;
        }
        if trimmed == "_Not set yet._" || trimmed == "_None._" || trimmed == "_None yet._" {
            continue;
        }
        match section {
            "Objective" => {
                if !trimmed.is_empty() || !objective_lines.is_empty() {
                    objective_lines.push(line);
                }
            }
            "Active Focus" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.active_focus.push(item);
                }
            }
            "Open Threads" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.open_threads.push(item);
                }
            }
            "Blockers" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.blockers.push(item);
                }
            }
            "Recent Milestones" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.recent_milestones.push(item);
                }
            }
            "Recent Compaction Snapshot" if !trimmed.is_empty() || !compaction_lines.is_empty() => {
                compaction_lines.push(line);
            }
            _ => {}
        }
    }
    doc.objective = objective_lines.join("\n").trim().to_owned();
    doc.compaction_snapshot = compaction_lines.join("\n").trim().to_owned();
    doc
}

pub(super) fn parse_bullet(trimmed: &str) -> Option<String> {
    let item = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))?
        .trim();
    if item.is_empty() {
        None
    } else {
        Some(item.to_owned())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct RulesFrontmatter {
    schema: String,
    #[serde(default)]
    rules: Vec<RuleEntry>,
}

#[derive(Serialize)]
struct RulesFrontmatterRef<'a> {
    schema: &'static str,
    rules: &'a [RuleEntry],
}

pub fn render_rules_markdown(rules: &[RuleEntry]) -> String {
    let fm = RulesFrontmatterRef {
        schema: "tofu.project_memory.rules.v1",
        rules,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    let mut out = format!("---\n{yaml_trimmed}\n---\n\n# Project Rules (Durable RuleBoard)\n\n");
    if rules.is_empty() {
        out.push_str("_No standing project rules recorded yet._\n");
        return out;
    }
    for rule in rules {
        let lock_badge = if rule.owner_locked {
            " [owner-locked]"
        } else {
            ""
        };
        out.push_str(&format!(
            "- `{}` ({}{}): {}\n",
            rule.key,
            rule.trust.as_str(),
            lock_badge,
            rule.value
        ));
    }
    out
}

pub fn parse_rules_markdown(raw: &str) -> Vec<RuleEntry> {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    let mut by_key: BTreeMap<String, RuleEntry> = BTreeMap::new();
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<RulesFrontmatter>(yaml) {
            for r in fm.rules {
                by_key.insert(r.key.clone(), r);
            }
        }
    }
    // Also tolerate hand-edited `- \`key\`: value` lines added outside frontmatter by external agents/humans.
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("- `")
            .or_else(|| trimmed.strip_prefix("* `"))
        else {
            continue;
        };
        let Some((key_raw, after_key)) = rest.split_once('`') else {
            continue;
        };
        let Ok(key) = validate_rule_key(key_raw) else {
            continue;
        };
        if by_key.contains_key(&key) {
            continue;
        }
        let Some((_, value_raw)) = after_key.split_once(':') else {
            continue;
        };
        let val = value_raw.trim();
        if !val.is_empty() {
            by_key.insert(
                key.clone(),
                RuleEntry {
                    key,
                    value: val.chars().take(MAX_RULE_VALUE_CHARS).collect(),
                    trust: TrustClass::Inferred,
                    owner_locked: false,
                    revision: 1,
                    updated_by: ActorClass::ExternalAgent,
                    updated_at: String::new(),
                    source_conversation_id: None,
                },
            );
        }
    }
    by_key.into_values().collect()
}

/// Returns `true` when text contains compacted context-ledger stub artifacts
/// that must never be crystallized into durable project memory or injected into
/// Layer-1 prompts.
pub fn contains_ledger_stub_artifact(text: &str) -> bool {
    text.contains("[L1 ArgStub:")
        || text.contains("_l1_omitted_bytes")
        || text.contains("_recall_hint")
        || text.contains("_l1_truncated_raw_args")
        || text.contains("recall_span(seq_start=")
}

pub fn render_index_markdown(
    manifest: &ProjectMemoryManifest,
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
) -> String {
    let active_items: Vec<&ProjectMemoryItem> = items.iter().filter(|i| i.is_active()).collect();
    let pending_count = active_items
        .iter()
        .filter(|i| i.review_state == ReviewState::Pending)
        .count();
    let mut out = String::new();
    out.push_str("# Project Memory Index (Generated — Do Not Hand-Edit)\n\n");
    out.push_str(&format!(
        "- **Project UID**: `{}` | **Revision**: {} | **Active Memories**: {} ({} pending review) | **Standing Rules**: {}\n",
        manifest.project_uid,
        manifest.revision,
        active_items.len(),
        pending_count,
        rules.len()
    ));
    out.push_str("- **Live Handoff State**: [`STATE.md`](STATE.md) | **Standing Rules**: [`RULES.md`](RULES.md)\n\n");
    if !state.objective.trim().is_empty() {
        out.push_str(&format!(
            "> **Current Objective:** {}\n\n",
            truncate_chars_single_line(&state.objective, 280)
        ));
    }

    for (kind, heading) in [
        (MemoryKind::Decision, "## Decisions (ADRs)"),
        (MemoryKind::Lesson, "## Lessons & Pitfalls"),
        (MemoryKind::Context, "## Domain Context"),
        (MemoryKind::Digest, "## Era & Milestone Digests"),
    ] {
        let group: Vec<&&ProjectMemoryItem> =
            active_items.iter().filter(|i| i.kind == kind).collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(heading);
        out.push('\n');
        for item in group {
            let pending_tag = if item.review_state == ReviewState::Pending {
                " [pending-review]"
            } else {
                ""
            };
            let tags_suffix = if item.tags.is_empty() {
                String::new()
            } else {
                format!(" `{}`", item.tags.join(","))
            };
            out.push_str(&format!(
                "- [{}]({}) `[{}]`{}{} — {}\n",
                item.title,
                item.relative_file_path(),
                item.trust.as_str(),
                pending_tag,
                tags_suffix,
                truncate_chars_single_line(&item.summary, 160),
            ));
        }
        out.push('\n');
    }

    if active_items.is_empty() {
        out.push_str("_No active project memories recorded yet._\n");
    }
    out
}

/// Renders the authority-gated Layer-1 Turn-1 index snapshot: includes ONLY
/// `ReviewState::Confirmed` durable cards (`Decision`, `Lesson`, `Context`)
/// free of compacted-ledger stub artifacts, while keeping unreviewed
/// `ReviewState::Pending` auto-distilled candidates and historical `Digest`
/// rollups out of Layer 1 (searchable on demand via `project_memory` / Layer 4).
pub fn render_turn1_confirmed_index_markdown(
    manifest: &ProjectMemoryManifest,
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
) -> Option<String> {
    let active_items: Vec<&ProjectMemoryItem> = items.iter().filter(|i| i.is_active()).collect();
    if active_items.is_empty() {
        return None;
    }
    let mut confirmed_durable: Vec<&ProjectMemoryItem> = Vec::new();
    let mut pending_count = 0usize;
    let mut digest_count = 0usize;
    for item in &active_items {
        if item.review_state == ReviewState::Pending {
            pending_count += 1;
            continue;
        }
        if item.kind == MemoryKind::Digest {
            digest_count += 1;
            continue;
        }
        if contains_ledger_stub_artifact(&item.title)
            || contains_ledger_stub_artifact(&item.summary)
        {
            continue;
        }
        confirmed_durable.push(*item);
    }

    if confirmed_durable.is_empty()
        && state.objective.trim().is_empty()
        && pending_count == 0
        && digest_count == 0
    {
        return None;
    }

    let mut out = String::new();
    out.push_str("# Project Memory Index (Confirmed Durable Memories)\n\n");
    out.push_str(&format!(
        "- **Project UID**: `{}` | **Revision**: {} | **Confirmed Memories**: {} | **Standing Rules**: {}\n",
        manifest.project_uid,
        manifest.revision,
        confirmed_durable.len(),
        rules.len()
    ));
    out.push_str("- **Live Handoff State**: [`STATE.md`](STATE.md) | **Standing Rules**: [`RULES.md`](RULES.md)\n");
    if pending_count > 0 || digest_count > 0 {
        out.push_str(&format!(
            "- _Omitted from Turn-1 snapshot: {} pending-review candidate(s), {} era digest(s) (searchable on demand via `project_memory`)._\n",
            pending_count, digest_count
        ));
    }
    out.push('\n');

    if !state.objective.trim().is_empty() {
        out.push_str(&format!(
            "> **Current Objective:** {}\n\n",
            truncate_chars_single_line(&state.objective, 280)
        ));
    }

    for (kind, heading) in [
        (MemoryKind::Decision, "## Decisions (ADRs)"),
        (MemoryKind::Lesson, "## Lessons & Pitfalls"),
        (MemoryKind::Context, "## Domain Context"),
    ] {
        let group: Vec<&&ProjectMemoryItem> = confirmed_durable
            .iter()
            .filter(|i| i.kind == kind)
            .collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(heading);
        out.push('\n');
        for item in group {
            let tags_suffix = if item.tags.is_empty() {
                String::new()
            } else {
                format!(" `{}`", item.tags.join(","))
            };
            out.push_str(&format!(
                "- [{}]({}) `[{}]`{} — {}\n",
                item.title,
                item.relative_file_path(),
                item.trust.as_str(),
                tags_suffix,
                truncate_chars_single_line(&item.summary, 160),
            ));
        }
        out.push('\n');
    }

    Some(out.trim_end().to_owned())
}
