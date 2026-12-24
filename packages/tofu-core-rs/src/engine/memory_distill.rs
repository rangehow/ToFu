//! Autonomous deterministic post-turn & post-compaction procedural lesson distiller.
//!
//! Zero extra LLM calls: inspects completed turn messages or compaction summaries
//! to extract high-signal procedural lessons:
//! 1. **Error -> Fix tool sequences** (failing build/test/edit followed by a
//!    verified fix or corrected command flags).
//! 2. **Explicit user corrections** (standing rules / negative directives stated
//!    by the user).
//! 3. **Newly discovered verified build/test/lint commands** (repo-specific
//!    invocation flags that succeeded).
//!
//! Consolidation reuses [`super::memory_index::consolidate_memory_write`] (Mem0
//! Jaccard deduplication + 3x recurrence graduation) and persists cards into
//! `.tofu/memory/lessons/` via [`ProjectMemoryStore`] with:
//! - `trust = "inferred"`, `review_state = "pending"` (human-reviewable),
//! - exact repo-relative `related_paths` + Git blob OID (`git_blob:<oid>`) &
//!   SHA-256 `EvidenceAnchor`s,
//! - automatic graduation draft materialization (`.tofu/memory/graduations/<id>/`)
//!   once a recurring lesson reaches `recurrence_count >= 3`.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tofu_memory::project_memory::compaction::GraduationDraft;
use tofu_memory::project_memory::{
    compute_source_fingerprint, normalize_relative_repo_path, ActorClass, CreateMemoryRequest,
    EvidenceAnchor, MemoryKind, ProjectMemoryError, ProjectMemoryStore, ReviewState, TrustClass,
    Visibility,
};
use tofu_memory::redact::redact_all_secrets;

use super::memory_index::{
    consolidate_memory_write, load_project_memory_records_fast, MemoryWriteInput,
};
use super::tools::checkpoint_git::is_workspace_mutating_tool;
use super::types::{Message, Role};

/// High-signal procedural lesson category detected deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistilledSignalKind {
    ErrorFixSequence,
    UserCorrection,
    BuildTestCommand,
}

impl DistilledSignalKind {
    pub fn as_tag(self) -> &'static str {
        match self {
            Self::ErrorFixSequence => "error-fix",
            Self::UserCorrection => "user-correction",
            Self::BuildTestCommand => "verified-command",
        }
    }
}

/// One deterministically extracted procedural lesson candidate ready for consolidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistilledLessonCandidate {
    pub kind: DistilledSignalKind,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub related_paths: Vec<String>,
    pub source_fingerprint: String,
}

/// Outcome summary of a post-turn or post-compaction distillation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DistillationReport {
    pub extracted_candidates: usize,
    pub created_ids: Vec<String>,
    pub merged_ids: Vec<String>,
    pub graduated_drafts: Vec<GraduationDraft>,
    pub skipped_secret: usize,
    pub skipped_locked_or_tombstoned: usize,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

fn is_tool_output_error(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("Error")
        || trimmed.starts_with("[Error")
        || trimmed.starts_with("error:")
        || trimmed.contains("error[E")
        || trimmed.contains("panicked at")
        || trimmed.contains("FAILED")
        || trimmed.contains("command not found")
        || trimmed.contains("Permission denied")
    {
        return true;
    }
    // Check explicit non-zero exit code marker emitted by `run_command`.
    if let Some(pos) = trimmed.find("[exit code:") {
        let rest = &trimmed[pos + "[exit code:".len()..];
        let code_str = rest
            .split([']', ' ', '\n'])
            .find(|s| !s.is_empty())
            .unwrap_or("");
        if let Ok(code) = code_str.parse::<i32>() {
            return code != 0;
        }
    }
    false
}

fn extract_cmd_string(args_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(args_json).ok()?;
    val.get("command")
        .or_else(|| val.get("cmd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_existing_repo_paths(workspace: &Path, args_json: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(args_json) else {
        return Vec::new();
    };
    let mut raw_paths = Vec::new();
    for key in [
        "path",
        "Path",
        "file_path",
        "filepath",
        "target_file",
        "destination",
        "to",
        "source",
        "from",
    ] {
        if let Some(p) = val.get(key).and_then(Value::as_str) {
            raw_paths.push(p.to_owned());
        }
    }
    if let Some(edits) = val.get("edits").and_then(Value::as_array) {
        for item in edits {
            if let Some(p) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
            {
                raw_paths.push(p.to_owned());
            }
        }
    }
    normalize_existing_workspace_paths(workspace, &raw_paths)
}

/// Rejects non-source build, runtime, log, cache, and worktree trees so
/// auto-distilled lessons never anchor ephemeral binaries or rolling logs
/// (e.g., `target/`, `logs/`, `data/`, `.tofu/`, `node_modules/`).
fn is_distillable_source_anchor_path(norm: &str) -> bool {
    !tofu_memory::project_memory::is_non_source_artifact_path(norm)
}

fn normalize_existing_workspace_paths(workspace: &Path, candidates: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in candidates {
        let trimmed = raw
            .trim()
            .trim_matches(['`', '"', '\'', ',', ';', '(', ')']);
        if trimmed.is_empty() {
            continue;
        }
        let rel_candidate = if Path::new(trimmed).is_absolute() {
            Path::new(trimmed)
                .strip_prefix(workspace)
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            Some(trimmed.to_owned())
        };
        if let Some(rel_raw) = rel_candidate {
            if let Ok(norm) = normalize_relative_repo_path(&rel_raw) {
                if is_distillable_source_anchor_path(&norm)
                    && workspace.join(&norm).exists()
                    && seen.insert(norm.clone())
                {
                    out.push(norm);
                }
            }
        }
    }
    out
}

fn extract_paths_mentioned_in_text(workspace: &Path, text: &str) -> Vec<String> {
    let tokens: Vec<String> = text
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| {
                matches!(
                    c,
                    '`' | '"'
                        | '\''
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | ','
                        | ';'
                        | ':'
                        | '.'
                        | '@'
                )
            })
            .to_owned()
        })
        .filter(|t| {
            t.contains('/') || t.ends_with(".toml") || t.ends_with(".json") || t.ends_with(".md")
        })
        .collect();
    normalize_existing_workspace_paths(workspace, &tokens)
}

fn command_executable_family(cmd: &str) -> Option<String> {
    // Skip leading `ENV=val` prefixes to identify the primary executable + subcommand.
    let mut parts = cmd
        .split_whitespace()
        .skip_while(|tok| tok.contains('=') && !tok.starts_with('-'));
    let exe = parts.next()?.trim_matches(['"', '\'']);
    let base = exe.rsplit('/').next().unwrap_or(exe);
    match base {
        "cargo" | "git" | "npm" | "pnpm" | "yarn" | "make" | "go" | "just" => {
            if let Some(sub) = parts.next().filter(|s| !s.starts_with('-')) {
                Some(format!("{base} {sub}"))
            } else {
                Some(base.to_owned())
            }
        }
        "pytest" | "vitest" | "jest" | "rustc" | "tsc" => Some(base.to_owned()),
        _ => Some(base.to_owned()),
    }
}

fn is_build_or_test_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let family = command_executable_family(&lower).unwrap_or_default();
    matches!(
        family.as_str(),
        "cargo test"
            | "cargo check"
            | "cargo clippy"
            | "cargo build"
            | "cargo fmt"
            | "make test"
            | "make ci"
            | "make build"
            | "make clippy"
            | "npm test"
            | "pnpm test"
            | "yarn test"
            | "go test"
            | "pytest"
            | "vitest"
            | "jest"
    ) || lower.starts_with("make test-")
        || lower.starts_with("just test")
}

fn has_notable_command_flags(cmd: &str) -> bool {
    cmd.contains("--locked")
        || cmd.contains("--offline")
        || cmd.contains("--features")
        || cmd.contains("--workspace")
        || cmd.contains(" -p ")
        || cmd.contains("--package")
        || cmd.contains("CARGO_TARGET_DIR=")
        || cmd.contains("--no-deps")
        || cmd.contains("-- -D warnings")
}

fn first_meaningful_error_line(content: &str) -> String {
    let clean = redact_all_secrets(content);
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("error[E")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("Error")
            || trimmed.contains("FAILED")
            || trimmed.contains("panicked at")
            || trimmed.contains("cannot find")
            || trimmed.contains("command not found")
        {
            return trimmed.chars().take(180).collect();
        }
    }
    clean
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("tool execution failed")
        .chars()
        .take(180)
        .collect()
}

/// Identifies harness-injected synthetic user envelopes (system failure notices,
/// worker settlement receipts, mid-reply context injections, compacted ledger
/// stubs) that must never be mistaken for explicit owner directives.
fn is_synthetic_harness_message(trimmed: &str) -> bool {
    if trimmed.starts_with('<')
        || trimmed.starts_with('/')
        || trimmed.contains("<system_turn_context")
        || tofu_memory::project_memory::contains_ledger_stub_artifact(trimmed)
    {
        return true;
    }
    const SYNTHETIC_BRACKET_PREFIXES: &[&str] = &[
        "[SYSTEM:",
        "[SYSTEM ",
        "[Worker ",
        "[Mid-reply ",
        "[Coordinator ",
        "[SubFrameReceipt",
        "[SupersededReceipt",
        "[MicroReceipt",
        "[Your previous response",
        "[Background ",
        "[Auto-",
        "[Turn ",
        "[Harness ",
        "[Task ",
        "[Concurrent change]",
    ];
    SYNTHETIC_BRACKET_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn looks_like_explicit_user_correction(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() < 16 || is_synthetic_harness_message(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let markers = [
        "always use ",
        "never use ",
        "don't use ",
        "do not use ",
        "don't ",
        "do not ",
        "instead of ",
        "remember to ",
        "from now on",
        "make sure to always ",
        "stop using ",
        "please use ",
        "不要",
        "以后请",
        "记住",
        "必须使用",
        "永远不要",
    ];
    markers.iter().any(|m| lower.contains(m))
}

#[derive(Debug, Clone)]
struct ObservedToolStep {
    tool_name: String,
    paths: Vec<String>,
    command: Option<String>,
    is_error: bool,
    output: String,
}

/// Deterministically extract high-signal procedural lessons from a completed
/// turn's chronological messages (zero LLM calls).
pub fn extract_procedural_lessons(
    workspace: &Path,
    messages: &[Message],
) -> Vec<DistilledLessonCandidate> {
    let mut call_map: HashMap<&str, (&str, &str)> = HashMap::new();
    for msg in messages {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                call_map.insert(
                    call.id.as_str(),
                    (call.name.as_str(), call.arguments.as_str()),
                );
            }
        }
    }

    let mut steps: Vec<ObservedToolStep> = Vec::new();
    let mut all_modified_paths: BTreeSet<String> = BTreeSet::new();
    for msg in messages {
        if msg.role != Role::Tool {
            continue;
        }
        let cid = msg.tool_call_id.as_deref().unwrap_or("");
        let Some((tool_name, args_json)) = call_map.get(cid).copied() else {
            continue;
        };
        let paths = extract_existing_repo_paths(workspace, args_json);
        let is_error = is_tool_output_error(&msg.content);
        if !is_error && is_workspace_mutating_tool(tool_name) && tool_name != "run_command" {
            for p in &paths {
                all_modified_paths.insert(p.clone());
            }
        }
        let command = (tool_name == "run_command")
            .then(|| extract_cmd_string(args_json))
            .flatten();
        steps.push(ObservedToolStep {
            tool_name: tool_name.to_owned(),
            paths,
            command,
            is_error,
            output: msg.content.clone(),
        });
    }

    let mut candidates: Vec<DistilledLessonCandidate> = Vec::new();
    let mut seen_fps: HashSet<String> = HashSet::new();
    let mut push_candidate = |cand: DistilledLessonCandidate| {
        if seen_fps.insert(cand.source_fingerprint.clone()) {
            candidates.push(cand);
        }
    };

    // 1. Error -> Fix tool sequences.
    let mut consumed_fixes: HashSet<usize> = HashSet::new();
    for (idx, step) in steps.iter().enumerate() {
        if !step.is_error {
            continue;
        }
        let err_line = first_meaningful_error_line(&step.output);

        // Case 1a & 1b: failing `run_command` followed by edits + passing command
        // OR corrected command invocation of the same family.
        if step.tool_name == "run_command" {
            let Some(failed_cmd) = step.command.as_deref() else {
                continue;
            };
            if tofu_memory::project_memory::contains_ledger_stub_artifact(failed_cmd)
                || tofu_memory::project_memory::contains_ledger_stub_artifact(&err_line)
            {
                continue;
            }
            let Some(family) = command_executable_family(failed_cmd) else {
                continue;
            };
            let mut intervening_edits: BTreeSet<String> = BTreeSet::new();
            for (later_idx, later) in steps.iter().enumerate().skip(idx + 1) {
                if !later.is_error
                    && is_workspace_mutating_tool(&later.tool_name)
                    && later.tool_name != "run_command"
                {
                    for p in &later.paths {
                        intervening_edits.insert(p.clone());
                    }
                    continue;
                }
                if !later.is_error && later.tool_name == "run_command" {
                    let Some(fixed_cmd) = later.command.as_deref() else {
                        continue;
                    };
                    if tofu_memory::project_memory::contains_ledger_stub_artifact(fixed_cmd) {
                        continue;
                    }
                    // Restrict shell error->fix distillation to genuine build/test/lint
                    // commands so transient exploration typos (`cd`, `jq`, `echo`, `rg`)
                    // never spam `.tofu/memory/lessons/`.
                    if !is_build_or_test_command(failed_cmd) && !is_build_or_test_command(fixed_cmd)
                    {
                        continue;
                    }
                    let same_family =
                        command_executable_family(fixed_cmd).as_deref() == Some(family.as_str());
                    if !same_family || consumed_fixes.contains(&later_idx) {
                        continue;
                    }
                    let cmd_changed = fixed_cmd.trim() != failed_cmd.trim();
                    if intervening_edits.is_empty() && !cmd_changed {
                        continue;
                    }
                    consumed_fixes.insert(later_idx);
                    let clean_failed = redact_all_secrets(failed_cmd);
                    let clean_fixed = redact_all_secrets(fixed_cmd);
                    let mut rel_paths: Vec<String> = intervening_edits.into_iter().collect();
                    for p in extract_paths_mentioned_in_text(workspace, &step.output) {
                        if !rel_paths.contains(&p) {
                            rel_paths.push(p);
                        }
                    }
                    let scope_label = rel_paths.first().cloned().unwrap_or_else(|| family.clone());
                    let title: String = format!("Fix `{family}` failure in `{scope_label}`")
                        .chars()
                        .take(160)
                        .collect();
                    let summary: String = if cmd_changed && rel_paths.is_empty() {
                        format!(
                            "`{clean_failed}` failed ({err_line}); use `{clean_fixed}` instead."
                        )
                    } else {
                        format!(
                            "Resolved `{family}` failure ({err_line}) by updating {} and verifying `{clean_fixed}`.",
                            rel_paths.join(", ")
                        )
                    }
                    .chars()
                    .take(360)
                    .collect();
                    let mut body = format!(
                        "## Symptom\nCommand `{clean_failed}` failed:\n> {err_line}\n\n## Resolution\nVerified fix with `{clean_fixed}`."
                    );
                    if !rel_paths.is_empty() {
                        body.push_str("\n\n## Anchored Files\n");
                        for p in &rel_paths {
                            body.push_str(&format!("- `{p}`\n"));
                        }
                    }
                    let mut tags = vec![
                        DistilledSignalKind::ErrorFixSequence.as_tag().to_owned(),
                        family.replace(' ', "-"),
                    ];
                    if cmd_changed {
                        tags.push("command-flags".to_owned());
                    }
                    let fp_seed = format!("{family}|{clean_fixed}|{}", rel_paths.join(","));
                    push_candidate(DistilledLessonCandidate {
                        kind: DistilledSignalKind::ErrorFixSequence,
                        title,
                        summary,
                        body,
                        tags,
                        related_paths: rel_paths,
                        source_fingerprint: compute_source_fingerprint(
                            "distill_error_fix",
                            &fp_seed,
                        ),
                    });
                    break;
                }
            }
        } else if !step.paths.is_empty() {
            if tofu_memory::project_memory::contains_ledger_stub_artifact(&step.output)
                || step.output.contains("compacted history placeholder")
            {
                continue;
            }
            // Case 1c: failing file-mutation tool followed by succeeding fix on same path.
            for (later_idx, later) in steps.iter().enumerate().skip(idx + 1) {
                if later.is_error || consumed_fixes.contains(&later_idx) {
                    continue;
                }
                let shared_path = step.paths.iter().find(|p| later.paths.contains(p));
                if let Some(path) = shared_path {
                    consumed_fixes.insert(later_idx);
                    let title: String = format!("Fix `{}` error on `{path}`", step.tool_name)
                        .chars()
                        .take(160)
                        .collect();
                    let summary: String = format!(
                        "`{}` failed on `{path}` ({err_line}) and succeeded on subsequent `{}`.",
                        step.tool_name, later.tool_name
                    )
                    .chars()
                    .take(360)
                    .collect();
                    let body = format!(
                        "## Symptom\n`{}` failed on `{path}`:\n> {err_line}\n\n## Resolution\nSucceeded via `{}` on `{path}`.",
                        step.tool_name, later.tool_name
                    );
                    let fp_seed = format!("{}|{path}|{err_line}", step.tool_name);
                    push_candidate(DistilledLessonCandidate {
                        kind: DistilledSignalKind::ErrorFixSequence,
                        title,
                        summary,
                        body,
                        tags: vec![
                            DistilledSignalKind::ErrorFixSequence.as_tag().to_owned(),
                            step.tool_name.clone(),
                        ],
                        related_paths: vec![path.clone()],
                        source_fingerprint: compute_source_fingerprint(
                            "distill_tool_fix",
                            &fp_seed,
                        ),
                    });
                    break;
                }
            }
        }
    }

    // 2. Explicit user corrections / standing directives.
    for msg in messages {
        if msg.role != Role::User || msg.is_meta {
            continue;
        }
        if !looks_like_explicit_user_correction(&msg.content) {
            continue;
        }
        let clean = redact_all_secrets(msg.content.trim());
        let first_line = clean
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(&clean);
        let title: String = format!("User guidance: {first_line}")
            .chars()
            .take(160)
            .collect();
        let summary: String = first_line.chars().take(360).collect();
        let mut rel_paths = extract_paths_mentioned_in_text(workspace, &clean);
        for p in &all_modified_paths {
            if !rel_paths.contains(p) {
                rel_paths.push(p.clone());
            }
        }
        let mut body = format!("## User Correction\n{clean}");
        if !rel_paths.is_empty() {
            body.push_str("\n\n## Related Paths\n");
            for p in &rel_paths {
                body.push_str(&format!("- `{p}`\n"));
            }
        }
        push_candidate(DistilledLessonCandidate {
            kind: DistilledSignalKind::UserCorrection,
            title,
            summary,
            body,
            tags: vec![DistilledSignalKind::UserCorrection.as_tag().to_owned()],
            related_paths: rel_paths,
            source_fingerprint: compute_source_fingerprint("distill_user_correction", &clean),
        });
    }

    // 3. Newly discovered verified build/test/lint commands with notable repo flags.
    for (idx, step) in steps.iter().enumerate() {
        if step.is_error || step.tool_name != "run_command" || consumed_fixes.contains(&idx) {
            continue;
        }
        let Some(cmd) = step.command.as_deref() else {
            continue;
        };
        if !is_build_or_test_command(cmd) || !has_notable_command_flags(cmd) {
            continue;
        }
        let clean_cmd = redact_all_secrets(cmd);
        let family = command_executable_family(&clean_cmd).unwrap_or_else(|| "build".to_owned());
        let mut rel_paths: Vec<String> = all_modified_paths.iter().cloned().collect();
        for manifest in ["Cargo.toml", "Makefile", "package.json", "go.mod"] {
            if workspace.join(manifest).is_file() && !rel_paths.iter().any(|p| p == manifest) {
                rel_paths.push(manifest.to_owned());
            }
        }
        let title: String = format!("Verified `{family}` command: `{clean_cmd}`")
            .chars()
            .take(160)
            .collect();
        let summary: String = format!("Verified command succeeded in workspace: `{clean_cmd}`")
            .chars()
            .take(360)
            .collect();
        let body = format!(
            "## Verified Command\n```sh\n{clean_cmd}\n```\n\nSucceeded cleanly during workspace verification."
        );
        push_candidate(DistilledLessonCandidate {
            kind: DistilledSignalKind::BuildTestCommand,
            title,
            summary,
            body,
            tags: vec![
                DistilledSignalKind::BuildTestCommand.as_tag().to_owned(),
                family.replace(' ', "-"),
            ],
            related_paths: rel_paths,
            source_fingerprint: compute_source_fingerprint("distill_verified_cmd", &clean_cmd),
        });
    }

    candidates
}

/// Extract high-signal procedural lessons from a post-compaction structured summary
/// (scanning `### Ruled Out / Dead Ends` and `### Binding Constraints & Decisions`).
pub fn extract_lessons_from_compaction_summary(
    workspace: &Path,
    summary: &str,
) -> Vec<DistilledLessonCandidate> {
    let mut candidates = Vec::new();
    let mut seen_fps = HashSet::new();
    let mut current_section = "";
    let mut modified_paths = Vec::new();

    for line in summary.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### ") {
            current_section = trimmed;
            continue;
        }
        if current_section.contains("Current Working State") {
            for p in extract_paths_mentioned_in_text(workspace, trimmed) {
                if !modified_paths.contains(&p) {
                    modified_paths.push(p);
                }
            }
        }
    }

    current_section = "";
    for line in summary.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### ") {
            current_section = trimmed;
            continue;
        }
        let Some(bullet) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .map(str::trim)
            .filter(|s| s.chars().count() >= 18)
        else {
            continue;
        };
        let is_ruled_out = current_section.contains("Ruled Out");
        let is_constraint = current_section.contains("Binding Constraints");
        if !is_ruled_out && !is_constraint {
            continue;
        }
        let clean = redact_all_secrets(bullet);
        if tofu_memory::project_memory::contains_ledger_stub_artifact(&clean) {
            continue;
        }
        let fp = compute_source_fingerprint("distill_compaction", &clean);
        if !seen_fps.insert(fp.clone()) {
            continue;
        }
        let mut rel_paths = extract_paths_mentioned_in_text(workspace, &clean);
        if rel_paths.is_empty() {
            rel_paths = modified_paths.clone();
        }
        let prefix = if is_ruled_out {
            "Avoid dead end"
        } else {
            "Binding constraint"
        };
        let title: String = format!("{prefix}: {clean}").chars().take(160).collect();
        let summary_text: String = clean.chars().take(360).collect();
        let body = format!("## {prefix} (Post-Compaction)\n{clean}");
        candidates.push(DistilledLessonCandidate {
            kind: if is_ruled_out {
                DistilledSignalKind::ErrorFixSequence
            } else {
                DistilledSignalKind::UserCorrection
            },
            title,
            summary: summary_text,
            body,
            tags: vec![
                "compaction-distilled".to_owned(),
                if is_ruled_out {
                    "pitfall".to_owned()
                } else {
                    "constraint".to_owned()
                },
            ],
            related_paths: rel_paths,
            source_fingerprint: fp,
        });
    }
    candidates
}

/// Consolidate extracted procedural lesson candidates via
/// [`consolidate_memory_write`] and persist into `.tofu/memory/lessons/` as
/// `review_state = "pending"` cards anchored to exact `related_paths` + Git
/// blob OIDs, materializing 3x-recurred graduation drafts automatically.
pub fn distill_and_consolidate_lessons(
    workspace: &Path,
    owner_user_id: u64,
    conversation_id: &str,
    candidates: &[DistilledLessonCandidate],
) -> DistillationReport {
    let mut report = DistillationReport {
        extracted_candidates: candidates.len(),
        ..DistillationReport::default()
    };
    if candidates.is_empty() || !workspace.is_dir() {
        return report;
    }

    let store = ProjectMemoryStore::new(workspace);
    let mut existing = load_project_memory_records_fast(workspace, owner_user_id);
    let now_ms = now_unix_ms();

    for (idx, cand) in candidates.iter().enumerate() {
        let fp_short = tofu_bytes_util::truncate_chars_str(&cand.source_fingerprint, 10);
        let generated_id = format!("les-auto-{fp_short}-{idx}");
        let consolidated = consolidate_memory_write(
            &existing,
            MemoryWriteInput {
                owner_user_id,
                requested_id: None,
                generated_id: &generated_id,
                name: &cand.title,
                description: &cand.summary,
                body: &cand.body,
                tags: cand.tags.clone(),
                scope: "project",
                supersedes_id: None,
                embedding: None,
                now_ms,
            },
        );

        let mut evidence: Vec<EvidenceAnchor> = Vec::new();
        for rel in &cand.related_paths {
            if let Some(anchor) = store.build_repo_file_anchor(
                rel,
                Some(format!(
                    "Anchored during {} distillation",
                    cand.kind.as_tag()
                )),
            ) {
                evidence.push(anchor);
            }
        }
        if !conversation_id.is_empty() {
            evidence.push(EvidenceAnchor {
                kind: "turn_distillation".to_owned(),
                r#ref: None,
                path: None,
                sha256: None,
                conversation_id: Some(conversation_id.to_owned()),
                turn_range: None,
                seq_range: None,
                episode_id: None,
                era_id: None,
                note: Some(format!("Auto-distilled ({})", cand.kind.as_tag())),
            });
        }

        if consolidated.merged_from_existing {
            match store.record_recurrence(
                &consolidated.memory_id,
                Some(&cand.body),
                &cand.tags,
                &cand.related_paths,
                &evidence,
                ActorClass::Compaction,
            ) {
                Ok((updated, maybe_draft)) => {
                    report.merged_ids.push(updated.id.clone());
                    if let Some(draft) = maybe_draft {
                        report.graduated_drafts.push(draft);
                    }
                    // Keep working slice synchronized so subsequent candidates see updated recurrence.
                    if let Some((ver, rec)) = existing.iter_mut().find(|(_, r)| {
                        r.get("id").and_then(Value::as_str) == Some(updated.id.as_str())
                    }) {
                        *ver = updated.revision;
                        *rec = consolidated.record;
                    }
                }
                Err(ProjectMemoryError::SecretRefused(_)) => {
                    report.skipped_secret += 1;
                }
                Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => {
                    report.skipped_locked_or_tombstoned += 1;
                }
                Err(_) => {}
            }
        } else {
            match store.create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Lesson,
                title: cand.title.clone(),
                summary: Some(cand.summary.clone()),
                body: cand.body.clone(),
                tags: cand.tags.clone(),
                related_paths: cand.related_paths.clone(),
                evidence,
                trust: Some(TrustClass::Inferred),
                review_state: Some(ReviewState::Pending),
                visibility: Some(Visibility::RepoShared),
                supersedes_id: None,
                source_fingerprint: Some(cand.source_fingerprint.clone()),
                author_agent: Some("tofu-lesson-distiller".to_owned()),
                actor: ActorClass::Compaction,
            }) {
                Ok(created) => {
                    let mut synced_rec = consolidated.record;
                    if let Some(obj) = synced_rec.as_object_mut() {
                        obj.insert("id".into(), Value::String(created.id.clone()));
                        obj.insert("review_state".into(), Value::String("pending".into()));
                    }
                    existing.push((created.revision, synced_rec));
                    report.created_ids.push(created.id);
                }
                Err(ProjectMemoryError::SecretRefused(_)) => {
                    report.skipped_secret += 1;
                }
                Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => {
                    report.skipped_locked_or_tombstoned += 1;
                }
                Err(_) => {}
            }
        }
    }

    report
}

/// Convenience post-turn entry point: extract high-signal procedural lessons
/// from `messages` and consolidate them into `.tofu/memory/lessons/`.
pub fn distill_turn_lessons(
    workspace: &Path,
    owner_user_id: u64,
    conversation_id: &str,
    messages: &[Message],
) -> DistillationReport {
    let candidates = extract_procedural_lessons(workspace, messages);
    distill_and_consolidate_lessons(workspace, owner_user_id, conversation_id, &candidates)
}

/// Convenience post-compaction entry point: extract procedural lessons from
/// a structured compaction summary and consolidate into `.tofu/memory/lessons/`.
pub fn distill_compaction_lessons(
    workspace: &Path,
    owner_user_id: u64,
    conversation_id: &str,
    summary: &str,
) -> DistillationReport {
    let candidates = extract_lessons_from_compaction_summary(workspace, summary);
    distill_and_consolidate_lessons(workspace, owner_user_id, conversation_id, &candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::ToolCall;
    use serde_json::json;

    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tofu-distill-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    fn tool_call_msg(id: &str, name: &str, args: Value) -> Message {
        Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments: args.to_string(),
            }],
            ..Message::default()
        }
    }

    fn tool_result_msg(id: &str, content: &str) -> Message {
        Message {
            role: Role::Tool,
            content: content.to_owned(),
            tool_call_id: Some(id.to_owned()),
            ..Message::default()
        }
    }

    #[test]
    fn distills_error_fix_user_correction_and_graduates_at_3x_with_git_blob_anchors() {
        let ws = temp_workspace("full-loop");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/parser.rs"), "pub fn parse() {}\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        let turn_msgs = vec![
            Message::text(
                Role::User,
                "Always use cargo test --locked --offline when verifying src/parser.rs",
            ),
            tool_call_msg(
                "c1",
                "run_command",
                json!({"command": "cargo test -p demo"}),
            ),
            tool_result_msg(
                "c1",
                "error[E0425]: cannot find value `x`\n[exit code: 101]",
            ),
            tool_call_msg(
                "c2",
                "edit_file",
                json!({"path": "src/parser.rs", "old_string": "parse", "new_string": "parse"}),
            ),
            tool_result_msg("c2", "Edited src/parser.rs"),
            tool_call_msg(
                "c3",
                "run_command",
                json!({"command": "cargo test --locked --offline -p demo"}),
            ),
            tool_result_msg("c3", "test result: ok. 1 passed; 0 failed"),
            Message::text(Role::Assistant, "Fixed and verified."),
        ];

        // First distillation creates pending lessons anchored to src/parser.rs + git blob OID.
        let r1 = distill_turn_lessons(&ws, 1, "conv-1", &turn_msgs);
        assert!(
            r1.created_ids.len() >= 2,
            "expected error-fix + user correction lessons, got {r1:?}"
        );
        let store = ProjectMemoryStore::new(&ws);
        let expected_blob = store.git_blob_oid("src/parser.rs").unwrap();
        for id in &r1.created_ids {
            let card = store.get_item(id).unwrap().unwrap();
            assert_eq!(card.review_state, ReviewState::Pending);
            assert_eq!(card.trust, TrustClass::Inferred);
            assert!(card.related_paths.contains(&"src/parser.rs".to_owned()));
            assert!(
                card.evidence
                    .iter()
                    .any(|e| e.r#ref.as_deref() == Some(&format!("git_blob:{expected_blob}"))),
                "expected git_blob anchor on distilled card: {:?}",
                card.evidence
            );
        }

        // 2nd recurrence merges instead of duplicating.
        let r2 = distill_turn_lessons(&ws, 1, "conv-2", &turn_msgs);
        assert!(r2.created_ids.is_empty());
        assert_eq!(r2.merged_ids.len(), r1.created_ids.len());
        assert!(r2.graduated_drafts.is_empty());

        // 3rd recurrence automatically materializes reviewable SKILL.md & AGENTS_SNIPPET.md drafts!
        let r3 = distill_turn_lessons(&ws, 1, "conv-3", &turn_msgs);
        assert!(r3.created_ids.is_empty());
        assert_eq!(r3.merged_ids.len(), r1.created_ids.len());
        assert!(
            !r3.graduated_drafts.is_empty(),
            "3x recurring distilled lessons must materialize graduation drafts"
        );
        for draft in &r3.graduated_drafts {
            assert!(draft.skill_draft_path.is_file());
            assert!(draft.agents_snippet_path.is_file());
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn distillation_ignores_build_artifacts_logs_and_worktree_outputs() {
        let ws = temp_workspace("ignore-non-source");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("target/debug")).unwrap();
        std::fs::create_dir_all(ws.join("logs")).unwrap();
        std::fs::create_dir_all(ws.join("data/worktrees/w1/src")).unwrap();
        std::fs::create_dir_all(ws.join(".tofu/worktrees/wt1/src")).unwrap();
        std::fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        std::fs::write(ws.join("src/app.rs"), "fn main() {}\n").unwrap();
        std::fs::write(ws.join("target/debug/tofu"), "binary").unwrap();
        std::fs::write(ws.join("logs/server-console.log"), "log line").unwrap();
        std::fs::write(ws.join("data/worktrees/w1/src/a.rs"), "wt").unwrap();
        std::fs::write(ws.join(".tofu/worktrees/wt1/src/b.rs"), "wt2").unwrap();
        std::fs::write(ws.join("node_modules/pkg/index.js"), "js").unwrap();

        let text = "Checked src/app.rs target/debug/tofu logs/server-console.log data/worktrees/w1/src/a.rs .tofu/worktrees/wt1/src/b.rs node_modules/pkg/index.js";
        let extracted = extract_paths_mentioned_in_text(&ws, text);
        assert_eq!(extracted, vec!["src/app.rs".to_owned()]);

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn distillation_ignores_synthetic_harness_notices_trivial_shells_and_l1_stubs() {
        let ws = temp_workspace("ignore-noise");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let noisy_msgs = vec![
            Message::text(
                Role::User,
                "[SYSTEM: UNRESOLVED TOOL FAILURE] Do not claim completion until tool succeeds.",
            ),
            Message::text(
                Role::User,
                "[Worker Settlement Notice worker=w1] Remember to verify before landing.",
            ),
            Message::text(
                Role::User,
                "[Mid-reply context injection] Do not repeat earlier reads.",
            ),
            Message::text(
                Role::User,
                "Never use ...[L1 ArgStub: omitted 700 bytes | call recall_span(seq_start=12, seq_end=12)]...",
            ),
            // Trivial shell retry (`cd`, `jq`, `rg`) must NOT become a project lesson.
            tool_call_msg("s1", "run_command", json!({"command": "cd nonexistent"})),
            tool_result_msg("s1", "sh: 1: cd: can't cd to nonexistent\n[exit code: 2]"),
            tool_call_msg("s2", "run_command", json!({"command": "cd src && ls"})),
            tool_result_msg("s2", "lib.rs"),
            tool_call_msg("s3", "run_command", json!({"command": "jq '.bad' foo.json"})),
            tool_result_msg("s3", "jq: error: syntax error\n[exit code: 3]"),
            tool_call_msg("s4", "run_command", json!({"command": "jq '.' foo.json"})),
            tool_result_msg("s4", "{}"),
            // Stub-echo tool error must NOT become a lesson.
            tool_call_msg(
                "s5",
                "edit_file",
                json!({"path": "src/lib.rs", "_l1_omitted_bytes": 500, "_recall_hint": "call recall_span(seq_start=9, seq_end=9)"}),
            ),
            tool_result_msg(
                "s5",
                "Error: invalid arguments for edit_file: arguments echoed compacted history placeholder key(s): _l1_omitted_bytes, _recall_hint",
            ),
            tool_call_msg(
                "s6",
                "edit_file",
                json!({"path": "src/lib.rs", "old_str": "ok", "new_str": "ok"}),
            ),
            tool_result_msg("s6", "Edited src/lib.rs"),
        ];

        let candidates = extract_procedural_lessons(&ws, &noisy_msgs);
        assert!(
            candidates.is_empty(),
            "synthetic notices, trivial shell retries, and L1 stub echoes must yield zero lessons, got: {candidates:?}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }
}
