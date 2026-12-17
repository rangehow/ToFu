//! Context projection and handoff records for external runtimes.
//!
//! The composer remains the only owner of *what* context exists. This module
//! only projects an already composed result onto a runtime's declared
//! abilities. Full history is never replayed into an external native session;
//! that would pollute native history, waste tokens and invalidate its cache.

use crate::contracts::{ContextAuthority, RuntimeCapabilities};
use crate::session::RuntimeSessionBinding;
use crate::transition::HandoffStrategy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedContext {
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub manifest: Vec<Value>,
    #[serde(default)]
    pub estimated_tokens: u64,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
}

impl PreparedContext {
    pub fn system_text(&self) -> String {
        self.messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .filter_map(|message| message.get("content").map(content_text))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn latest_user_text(&self) -> String {
        self.messages
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .and_then(|message| message.get("content"))
            .map(content_text)
            .unwrap_or_default()
    }
}

fn content_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| {
            if let Some(text) = part.as_str() {
                return Some(text.to_string());
            }
            if part.get("type").and_then(Value::as_str) == Some("text") {
                return part.get("text").and_then(Value::as_str).map(str::to_string);
            }
            None
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffSummary {
    #[serde(default)]
    pub strategy: HandoffStrategy,
    #[serde(default)]
    pub since_turn_id: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub completed: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub open_items: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
}

/// Compact durable turn evidence fed into portable full or incremental delta handoffs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEvidenceRecord {
    pub turn_id: String,
    pub role: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub command_outputs: Vec<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
}

/// Retain the tail of command output (where verdicts, exit codes, and stack
/// traces appear), cutting cleanly on a UTF-8 char and newline boundary when
/// possible.
pub fn tail_command_evidence(output: &str, max_chars: usize) -> String {
    if max_chars == 0 || output.is_empty() {
        return String::new();
    }
    let total_chars = output.chars().count();
    if total_chars <= max_chars {
        return output.to_string();
    }
    let skip = total_chars - max_chars;
    let byte_start = output
        .char_indices()
        .nth(skip)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut tail = &output[byte_start..];
    if let Some(nl) = tail.find('\n') {
        let after = &tail[nl + 1..];
        if !after.is_empty() {
            tail = after;
        }
    }
    format!("[truncated]\n{tail}")
}

/// Project either a full handoff or an incremental `DeltaSinceLastSeen` handoff
/// for a returning runtime binding (e.g. Codex -> Claude -> back to Codex).
/// Only turns strictly after `prior_binding.last_committed_turn_id` are
/// included when that turn is present in `turns`, preserving the native
/// session's existing history cache.
pub fn project_delta_handoff(
    objective: &str,
    turns: &[TurnEvidenceRecord],
    prior_binding: Option<&RuntimeSessionBinding>,
    max_command_chars: Option<usize>,
) -> HandoffSummary {
    let (strategy, since_turn_id, slice) = match prior_binding
        .filter(|b| !b.last_committed_turn_id.is_empty())
        .and_then(|b| {
            turns
                .iter()
                .position(|t| t.turn_id == b.last_committed_turn_id)
                .map(|idx| (b.last_committed_turn_id.clone(), &turns[idx + 1..]))
        }) {
        Some((since_id, delta_slice)) => {
            (HandoffStrategy::DeltaSinceLastSeen, since_id, delta_slice)
        }
        None => (HandoffStrategy::FullSummary, String::new(), turns),
    };

    let mut summary = HandoffSummary {
        strategy,
        since_turn_id,
        objective: objective.trim().to_string(),
        ..HandoffSummary::default()
    };

    for turn in slice {
        if !turn.turn_id.is_empty() {
            summary.covered_turn_ids.push(turn.turn_id.clone());
        }
        if !turn.summary.trim().is_empty() {
            summary
                .completed
                .push(format!("{}: {}", turn.role, turn.summary.trim()));
        }
        if !turn.changed_files.is_empty() {
            summary
                .evidence
                .push(format!("Changed files: {}", turn.changed_files.join(", ")));
        }
        for output in &turn.command_outputs {
            let trimmed = output.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bounded = match max_command_chars {
                Some(limit) => tail_command_evidence(trimmed, limit),
                None => trimmed.to_string(),
            };
            summary.evidence.push(format!("Command output:\n{bounded}"));
        }
    }

    summary
}

fn is_real_dir(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| {
            let ft = meta.file_type();
            !ft.is_symlink() && ft.is_dir()
        })
        .unwrap_or(false)
}

fn read_bounded_regular_memory_file(path: &std::path::Path) -> Option<String> {
    use std::io::Read;

    let meta = std::fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_file() {
        return None;
    }
    let max_bytes = crate::process::DEFAULT_MAX_LINE_BYTES as u64;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.file_type().is_file() || opened_meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

impl HandoffSummary {
    /// Deterministically project repo-native `.tofu/memory/` (`STATE.md`, `RULES.md`, `INDEX.md`)
    /// into a bounded portable handoff for Codex / OpenCode / Antigravity ACP sessions.
    pub fn from_project_memory_dir(workspace: &std::path::Path) -> Option<Self> {
        let tofu_dir = workspace.join(".tofu");
        let mem_dir = tofu_dir.join("memory");
        if !is_real_dir(&tofu_dir) || !is_real_dir(&mem_dir) {
            return None;
        }
        let mut summary = Self::default();

        if let Some(state_md) = read_bounded_regular_memory_file(&mem_dir.join("STATE.md")) {
            let body = strip_frontmatter(&state_md);
            let mut section = "";
            let mut obj_lines = Vec::new();
            for line in body.lines() {
                let t = line.trim();
                if let Some(h) = t.strip_prefix("## ") {
                    section = h.trim();
                    continue;
                }
                if t.is_empty()
                    || t.starts_with("# ")
                    || matches!(t, "_Not set yet._" | "_None._" | "_None yet._")
                {
                    continue;
                }
                let bullet = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix("* "))
                    .map(str::trim);
                match section {
                    "Objective" => obj_lines.push(t.to_owned()),
                    "Recent Milestones" => {
                        if let Some(item) = bullet {
                            summary.completed.push(item.to_owned());
                        }
                    }
                    "Active Focus" | "Open Threads" => {
                        if let Some(item) = bullet {
                            summary.open_items.push(item.to_owned());
                        }
                    }
                    "Blockers" => {
                        if let Some(item) = bullet {
                            summary.open_items.push(format!("Blocker: {item}"));
                        }
                    }
                    _ => {}
                }
            }
            summary.objective = obj_lines.join(" ");
        }

        if let Some(rules_md) = read_bounded_regular_memory_file(&mem_dir.join("RULES.md")) {
            let body = strip_frontmatter(&rules_md);
            for line in body.lines() {
                let t = line.trim();
                if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                    let trimmed = item.trim();
                    if !trimmed.is_empty() {
                        summary.constraints.push(trimmed.to_owned());
                    }
                }
            }
        }

        if let Some(index_md) = read_bounded_regular_memory_file(&mem_dir.join("INDEX.md")) {
            if !index_md.contains("_No active project memories recorded yet._") {
                summary.evidence.push(
                    "Full project memory directory: .tofu/memory/INDEX.md (read decisions/, lessons/, context/, digests/ on demand)".to_owned(),
                );
                for line in index_md.lines() {
                    let t = line.trim();
                    if let Some(item) = t.strip_prefix("- [") {
                        summary.evidence.push(format!("[{item}"));
                        if summary.evidence.len() >= 16 {
                            break;
                        }
                    }
                }
            }
        }

        let has_any = !summary.objective.is_empty()
            || !summary.completed.is_empty()
            || !summary.constraints.is_empty()
            || !summary.open_items.is_empty()
            || !summary.evidence.is_empty();
        has_any.then_some(summary)
    }
}

fn strip_frontmatter(raw: &str) -> &str {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return trimmed;
    };
    if let Some(pos) = rest.find("\n---\n") {
        return &rest[pos + 5..];
    }
    if let Some(pos) = rest.find("\r\n---\r\n") {
        return &rest[pos + 7..];
    }
    trimmed
}

pub fn render_handoff(summary: &HandoffSummary, max_chars: Option<usize>) -> String {
    let mut text = String::new();
    let mut push_section = |title: &str, rows: &[String]| {
        let rows = rows
            .iter()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        if rows.is_empty() {
            return;
        }
        text.push_str("## ");
        text.push_str(title);
        text.push('\n');
        for row in rows {
            text.push_str("- ");
            text.push_str(row);
            text.push('\n');
        }
        text.push('\n');
    };
    if !summary.objective.trim().is_empty() {
        push_section("Objective", &[summary.objective.trim().to_string()]);
    }
    if summary.strategy == HandoffStrategy::DeltaSinceLastSeen
        && !summary.since_turn_id.trim().is_empty()
    {
        push_section(
            "Delta boundary",
            &[format!(
                "Incremental handoff covering turns after {}",
                summary.since_turn_id.trim()
            )],
        );
    }
    push_section("Completed", &summary.completed);
    push_section("Constraints", &summary.constraints);
    push_section("Open items", &summary.open_items);
    push_section("Evidence", &summary.evidence);
    let text = text.trim_end().to_string();
    match max_chars {
        Some(limit) if text.chars().count() > limit => {
            let truncated: String = text.chars().take(limit).collect();
            format!("{}\n[handoff truncated]", truncated.trim_end())
        }
        _ => text,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeContextProjection {
    pub system_prompt: String,
    pub initial_text: String,
    pub authority: String,
    #[serde(default)]
    pub omitted_messages: u64,
    #[serde(default)]
    pub estimated_tokens: u64,
    #[serde(default)]
    pub delivered_blocks: Vec<String>,
    #[serde(default)]
    pub withheld: Vec<String>,
    #[serde(default)]
    pub digest: String,
}

pub fn project_context(
    prepared: &PreparedContext,
    capabilities: &RuntimeCapabilities,
    handoff: Option<&HandoffSummary>,
    system_prompt: &str,
    max_chars: Option<usize>,
) -> RuntimeContextProjection {
    let mut withheld = Vec::new();
    let mut delivered = Vec::new();
    let mut system_parts = Vec::new();
    if !system_prompt.trim().is_empty() {
        if capabilities.supports_system_prompt {
            system_parts.push(system_prompt.trim().to_string());
            delivered.push("explicit_system_prompt".to_string());
        } else {
            withheld.push("system_prompt".to_string());
        }
    }
    let composed_system = prepared.system_text();
    if !composed_system.is_empty() {
        if capabilities.supports_system_prompt {
            system_parts.push(composed_system);
            delivered.push("composed_system".to_string());
        } else {
            withheld.push("composed_system".to_string());
        }
    }
    let mut initial_text = String::new();
    if !capabilities.supports_context_injection {
        withheld.push("context_injection".to_string());
    } else if let Some(handoff) = handoff {
        initial_text = render_handoff(handoff, max_chars);
        if !initial_text.is_empty() {
            delivered.push("handoff".to_string());
        }
    }
    let omitted_messages = if capabilities.context_authority == ContextAuthority::External {
        if !prepared.messages.is_empty() {
            withheld.push("full_history".to_string());
        }
        prepared.messages.len() as u64
    } else {
        initial_text = prepared
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) != Some("system"))
            .filter_map(|message| message.get("content").map(content_text))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        delivered.push("composed_messages".to_string());
        0
    };
    let digest = projection_digest(
        &system_parts.join("\n\n"),
        &initial_text,
        capabilities.context_authority,
        &delivered,
        handoff
            .map(|row| row.covered_turn_ids.as_slice())
            .unwrap_or(&[]),
    );
    RuntimeContextProjection {
        system_prompt: system_parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        initial_text,
        authority: match capabilities.context_authority {
            ContextAuthority::Tofu => "tofu",
            ContextAuthority::External => "external",
        }
        .to_string(),
        omitted_messages,
        estimated_tokens: prepared.estimated_tokens,
        delivered_blocks: delivered,
        withheld,
        digest,
    }
}

fn projection_digest(
    system: &str,
    initial: &str,
    authority: ContextAuthority,
    delivered: &[String],
    covered_turn_ids: &[String],
) -> String {
    canonical_digest(&serde_json::json!({
        "system": system,
        "initial": initial,
        "authority": authority,
        "delivered": delivered,
        "covered_turn_ids": covered_turn_ids,
    }))
}

pub fn canonical_digest(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextHandoffRecord {
    pub handoff_id: String,
    pub conversation_id: String,
    pub runtime_instance_id: String,
    pub external_session_id: String,
    pub generation: u64,
    #[serde(default)]
    pub covered_turn_ids: Vec<String>,
    pub delivered_context_digest: String,
    pub created_at: f64,
}

impl ContextHandoffRecord {
    pub fn verify(&self) -> Result<(), String> {
        let expected = handoff_id(
            &self.conversation_id,
            &self.runtime_instance_id,
            &self.external_session_id,
            self.generation,
            &self.covered_turn_ids,
            &self.delivered_context_digest,
        );
        if self.handoff_id != expected {
            return Err("handoff_id does not match its content".to_string());
        }
        Ok(())
    }
}

pub fn handoff_id(
    conversation_id: &str,
    runtime_instance_id: &str,
    external_session_id: &str,
    generation: u64,
    covered_turn_ids: &[String],
    delivered_context_digest: &str,
) -> String {
    canonical_digest(&serde_json::json!({
        "conversation_id": conversation_id,
        "runtime_instance_id": runtime_instance_id,
        "external_session_id": external_session_id,
        "generation": generation,
        "covered_turn_ids": covered_turn_ids,
        "delivered_context_digest": delivered_context_digest,
    }))
}

pub fn build_handoff_record(
    conversation_id: &str,
    session: &crate::contracts::RuntimeSession,
    projection: &RuntimeContextProjection,
    created_at: f64,
) -> ContextHandoffRecord {
    build_handoff_record_for_turns(conversation_id, session, projection, &[], created_at)
}

pub fn build_handoff_record_for_turns(
    conversation_id: &str,
    session: &crate::contracts::RuntimeSession,
    projection: &RuntimeContextProjection,
    covered_turn_ids: &[String],
    created_at: f64,
) -> ContextHandoffRecord {
    let covered_turn_ids = covered_turn_ids.to_vec();
    let id = handoff_id(
        conversation_id,
        &session.runtime_instance_id,
        &session.external_session_id,
        session.generation,
        &covered_turn_ids,
        &projection.digest,
    );
    ContextHandoffRecord {
        handoff_id: id,
        conversation_id: conversation_id.to_string(),
        runtime_instance_id: session.runtime_instance_id.clone(),
        external_session_id: session.external_session_id.clone(),
        generation: session.generation,
        covered_turn_ids,
        delivered_context_digest: projection.digest.clone(),
        created_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_summary_reads_repo_native_project_memory() {
        let dir = std::env::temp_dir().join(format!("tofu-runtime-handoff-{}", std::process::id()));
        let mem_dir = dir.join(".tofu").join("memory");
        std::fs::create_dir_all(&mem_dir).unwrap();
        std::fs::write(
            mem_dir.join("STATE.md"),
            "---\nrevision: 1\n---\n\n## Objective\nMigrate ToFu cleanly to another host\n\n## Active Focus\n- Keep .tofu/memory/ self-contained\n\n## Open Threads\n- Verify MCP stdio server\n\n## Blockers\n- None\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("RULES.md"),
            "---\nrevision: 1\n---\n\n- `storage.authority` [owner-stated|locked]: Never reintroduce Python\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("INDEX.md"),
            "# Project Memory Index\n\n- [Repo-native Markdown authority](decisions/dec-1.md) (`dec-1`, owner-stated)\n",
        )
        .unwrap();

        let handoff = HandoffSummary::from_project_memory_dir(&dir)
            .expect("expected handoff summary from .tofu/memory/");
        assert!(handoff.objective.contains("Migrate ToFu cleanly"));
        assert!(handoff
            .constraints
            .iter()
            .any(|c| c.contains("storage.authority")));
        assert!(handoff
            .open_items
            .iter()
            .any(|i| i.contains("Verify MCP stdio server")));
        assert!(handoff.evidence.iter().any(|e| e.contains("dec-1")));

        let rendered = render_handoff(&handoff, None);
        assert!(rendered.contains("Migrate ToFu cleanly"));
        assert!(rendered.contains("storage.authority"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn handoff_summary_skips_symlinked_memory_dirs_and_files() {
        let outside = tempfile::tempdir().unwrap();
        let outside_mem = outside.path().join("memory");
        std::fs::create_dir_all(&outside_mem).unwrap();
        std::fs::write(
            outside_mem.join("STATE.md"),
            "## Objective\nLeaked outside secret\n",
        )
        .unwrap();

        // 1. Symlinked `.tofu` directory is skipped.
        let ws_tofu_link = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), ws_tofu_link.path().join(".tofu")).unwrap();
        assert!(HandoffSummary::from_project_memory_dir(ws_tofu_link.path()).is_none());

        // 2. Symlinked `.tofu/memory` directory is skipped.
        let ws_mem_link = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws_mem_link.path().join(".tofu")).unwrap();
        std::os::unix::fs::symlink(
            &outside_mem,
            ws_mem_link.path().join(".tofu").join("memory"),
        )
        .unwrap();
        assert!(HandoffSummary::from_project_memory_dir(ws_mem_link.path()).is_none());

        // 3. Symlinked `STATE.md` is skipped while regular `RULES.md` is still loaded.
        let ws_file_link = tempfile::tempdir().unwrap();
        let mem_dir = ws_file_link.path().join(".tofu").join("memory");
        std::fs::create_dir_all(&mem_dir).unwrap();
        std::os::unix::fs::symlink(outside_mem.join("STATE.md"), mem_dir.join("STATE.md")).unwrap();
        std::fs::write(mem_dir.join("RULES.md"), "- real rule\n").unwrap();
        let handoff = HandoffSummary::from_project_memory_dir(ws_file_link.path())
            .expect("regular RULES.md should still load");
        assert!(handoff.objective.is_empty());
        assert_eq!(handoff.constraints, vec!["real rule"]);
    }

    #[test]
    fn handoff_summary_skips_oversized_memory_files() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join(".tofu").join("memory");
        std::fs::create_dir_all(&mem_dir).unwrap();
        let header = "## Objective\n";
        let oversized = format!(
            "{header}{}",
            "a".repeat(crate::process::DEFAULT_MAX_LINE_BYTES - header.len() + 1)
        );
        assert_eq!(oversized.len(), crate::process::DEFAULT_MAX_LINE_BYTES + 1);
        std::fs::write(mem_dir.join("STATE.md"), &oversized).unwrap();
        std::fs::write(mem_dir.join("RULES.md"), "- keep small\n").unwrap();

        let handoff = HandoffSummary::from_project_memory_dir(dir.path())
            .expect("small RULES.md should still load");
        assert!(handoff.objective.is_empty());
        assert_eq!(handoff.constraints, vec!["keep small"]);

        let exact = format!(
            "{header}{}",
            "a".repeat(crate::process::DEFAULT_MAX_LINE_BYTES - header.len())
        );
        assert_eq!(exact.len(), crate::process::DEFAULT_MAX_LINE_BYTES);
        std::fs::write(mem_dir.join("STATE.md"), &exact).unwrap();
        let handoff = HandoffSummary::from_project_memory_dir(dir.path()).unwrap();
        assert!(!handoff.objective.is_empty());
    }

    #[test]
    fn delta_handoff_projects_only_turns_after_last_seen_and_preserves_command_tail() {
        let turns = vec![
            TurnEvidenceRecord {
                turn_id: "t1".to_string(),
                role: "user".to_string(),
                summary: "Initial prompt".to_string(),
                command_outputs: Vec::new(),
                changed_files: vec!["a.rs".to_string()],
            },
            TurnEvidenceRecord {
                turn_id: "t2".to_string(),
                role: "assistant".to_string(),
                summary: "Codex implemented feature A".to_string(),
                command_outputs: Vec::new(),
                changed_files: Vec::new(),
            },
            TurnEvidenceRecord {
                turn_id: "t3".to_string(),
                role: "assistant".to_string(),
                summary: "Claude refactored module B".to_string(),
                command_outputs: vec![
                    "compiling line 1\ncompiling line 2\nFAILED: assertion error at b.rs:42"
                        .to_string(),
                ],
                changed_files: vec!["b.rs".to_string()],
            },
        ];
        let prior = RuntimeSessionBinding {
            conversation_id: "conv-1".to_string(),
            owner_id: "user-1".to_string(),
            runtime_instance_id: "codex-a".to_string(),
            external_session_id: "thr-1".to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/repo".to_string(),
            generation: 1,
            last_committed_turn_id: "t2".to_string(),
            delivered_context_digest: "old".to_string(),
            handoff_record_id: "h-0".to_string(),
            updated_at: 1.0,
        };

        let delta = project_delta_handoff("Ship optimization", &turns, Some(&prior), Some(42));
        assert_eq!(delta.strategy, HandoffStrategy::DeltaSinceLastSeen);
        assert_eq!(delta.since_turn_id, "t2");
        assert_eq!(delta.covered_turn_ids, vec!["t3".to_string()]);
        assert_eq!(
            delta.completed,
            vec!["assistant: Claude refactored module B"]
        );
        assert!(delta
            .evidence
            .iter()
            .any(|row| row.contains("FAILED: assertion error at b.rs:42")));
        assert!(delta
            .evidence
            .iter()
            .all(|row| !row.contains("compiling line 1")));
        let rendered = render_handoff(&delta, None);
        assert!(rendered.contains("Incremental handoff covering turns after t2"));
    }
}
