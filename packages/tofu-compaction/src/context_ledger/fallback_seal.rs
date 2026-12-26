//! The single repository-wide deterministic archive synthesizer.
//!
//! `tofu-db` sits at the bottom of the dependency tree, so this module can be
//! called from a database write transaction (`turn.ledger.append_group`'s 85%
//! emergency ladder) and by an `AsyncModelSummary` failure degrading to
//! `"fallback_deterministic": true`. Both callers share exactly one
//! implementation, and synthesis never performs network I/O: progress is
//! guaranteed even while every provider is unavailable.
//!
//! A pure tool-call assistant step has `content_text == ""`; it therefore
//! must surface its tool names and L1 argument documents here, or the archive
//! would lose what the step did.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write;

use super::l1_skeleton::{
    calibrated_token_count, failure_evidence, utf8_prefix_by_bytes, utf8_suffix_by_bytes,
};
use super::span_ledger::{
    ArchiveOrigin, EpisodeBlock, EraBlock, FrameId, SeqNo, SpanRecord, SpanRole,
};

fn clip_trimmed(text: &str, max_bytes: usize) -> String {
    utf8_prefix_by_bytes(text.trim(), max_bytes)
        .trim_end()
        .to_owned()
}

fn scan_code_tokens(text: &str, touched: &mut BTreeSet<String>, anchors: &mut BTreeSet<String>) {
    for token in text.split(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | ',' | ';' | '`' | ':'
            )
    }) {
        if !(4..=120).contains(&token.len()) {
            continue;
        }
        if [
            ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".css", ".html", ".json",
            ".toml", ".yaml", ".yml", ".md", ".sh", ".sql",
        ]
        .iter()
        .any(|extension| token.ends_with(extension))
            && touched.len() < 32
        {
            touched.insert(token.to_owned());
            if anchors.len() < 40 {
                anchors.insert(token.to_ascii_lowercase());
            }
        } else if token.contains('_')
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && anchors.len() < 40
        {
            anchors.insert(token.to_ascii_lowercase());
        }
    }
}

/// Runtime wrapper envelopes injected as non-meta user messages that should
/// never crowd out real human intent in deterministic episode narratives.
fn is_runtime_boilerplate_user_text(trimmed: &str) -> bool {
    trimmed.starts_with("<disclosed_tools>")
        || trimmed.starts_with("[Mid-reply context injection (nonhuman")
        || trimmed.starts_with("<system_turn_context>")
        || trimmed.starts_with("<archived_conversation_ledger>")
        || trimmed.starts_with("<compaction_handoff>")
        || trimmed.starts_with("<long_term_rules>")
}

/// Extract distinct tool names invoked via `tools.invoke("name", ...)`,
/// `tools.call("name", ...)`, `tools.plan("name", ...)`, or
/// `tools.result("name", ...)` inside a PTC JavaScript snippet.
fn extract_ptc_code_tool_names(code: &str) -> Vec<String> {
    const PREFIXES: &[&str] = &[
        "tools.invoke(",
        "tools.call(",
        "tools.plan(",
        "tools.result(",
    ];
    let mut found = Vec::new();
    let bytes = code.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && found.len() < 4 {
        let rest = &code[idx..];
        let matched_len = PREFIXES
            .iter()
            .find_map(|prefix| rest.starts_with(prefix).then_some(prefix.len()));
        if let Some(prefix_len) = matched_len {
            let after = rest[prefix_len..].trim_start();
            let mut chars = after.chars();
            if let Some(quote @ ('"' | '\'')) = chars.next() {
                let tail = chars.as_str();
                if let Some(end) = tail.find(quote) {
                    let name = tail[..end].trim();
                    if !name.is_empty()
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                        && !found.iter().any(|existing| existing == name)
                    {
                        found.push(name.to_owned());
                    }
                    idx += prefix_len + 1 + end + 1;
                    continue;
                }
            }
            idx += prefix_len;
        } else {
            let step = rest.chars().next().map_or(1, char::len_utf8);
            idx += step;
        }
    }
    found
}

fn extract_tool_call_brief(
    tool_name: &str,
    args_l1_json: &str,
    touched: &mut BTreeSet<String>,
    anchors: &mut BTreeSet<String>,
) -> String {
    extract_tool_call_brief_depth(tool_name, args_l1_json, touched, anchors, 0)
}

fn extract_tool_call_brief_depth(
    tool_name: &str,
    args_l1_json: &str,
    touched: &mut BTreeSet<String>,
    anchors: &mut BTreeSet<String>,
    depth: u8,
) -> String {
    if anchors.len() < 40 {
        anchors.insert(tool_name.to_ascii_lowercase());
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(args_l1_json) {
        if depth == 0 && matches!(tool_name, "execute" | "execute_tools" | "execute_program") {
            if let Some(calls) = map.get("calls").and_then(Value::as_array) {
                let mut inner_briefs = Vec::new();
                let mut total_calls = 0usize;
                for call in calls {
                    let Some(obj) = call.as_object() else {
                        continue;
                    };
                    let Some(inner_name) = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    total_calls += 1;
                    let inner_args = match obj.get("arguments") {
                        Some(Value::String(raw)) => raw.clone(),
                        Some(other) if !other.is_null() => other.to_string(),
                        _ => "{}".to_owned(),
                    };
                    scan_code_tokens(&inner_args, touched, anchors);
                    let brief = extract_tool_call_brief_depth(
                        inner_name,
                        &inner_args,
                        touched,
                        anchors,
                        depth + 1,
                    );
                    if !inner_briefs.contains(&brief) && inner_briefs.len() < 3 {
                        inner_briefs.push(brief);
                    }
                }
                if !inner_briefs.is_empty() {
                    let suffix = if total_calls > inner_briefs.len() {
                        format!(", +{}", total_calls - inner_briefs.len())
                    } else {
                        String::new()
                    };
                    return format!("{tool_name}({}{suffix})", inner_briefs.join(", "));
                }
            }
            if let Some(code) = map
                .get("code")
                .or_else(|| map.get("program"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                scan_code_tokens(code, touched, anchors);
                let invoked = extract_ptc_code_tool_names(code);
                if !invoked.is_empty() {
                    for name in &invoked {
                        if anchors.len() < 40 {
                            anchors.insert(name.to_ascii_lowercase());
                        }
                    }
                    return format!("{tool_name}({})", invoked.join(", "));
                }
                if let Some(first_line) = code
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with("//"))
                {
                    let preview = utf8_prefix_by_bytes(first_line, 72);
                    return format!("{tool_name}({preview})");
                }
            }
        }
        for key in [
            "path",
            "file_path",
            "filepath",
            "target_file",
            "old_path",
            "new_path",
        ] {
            if let Some(path) = map
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
            {
                let clean_path = utf8_prefix_by_bytes(path, 120).to_owned();
                if touched.len() < 32 {
                    touched.insert(clean_path.clone());
                }
                if anchors.len() < 40 {
                    anchors.insert(clean_path.to_ascii_lowercase());
                }
                return format!("{tool_name}({clean_path})");
            }
        }
        for array_key in ["reads", "edits", "paths"] {
            if let Some(items) = map.get(array_key).and_then(Value::as_array) {
                let mut extracted = Vec::new();
                for item in items {
                    let path_opt = item.as_str().or_else(|| {
                        item.as_object().and_then(|obj| {
                            ["path", "file_path", "filepath", "target_file"]
                                .iter()
                                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                        })
                    });
                    if let Some(path) = path_opt.map(str::trim).filter(|p| !p.is_empty()) {
                        let clean_path = utf8_prefix_by_bytes(path, 120).to_owned();
                        if touched.len() < 32 {
                            touched.insert(clean_path.clone());
                        }
                        if anchors.len() < 40 {
                            anchors.insert(clean_path.to_ascii_lowercase());
                        }
                        if !extracted.contains(&clean_path) && extracted.len() < 3 {
                            extracted.push(clean_path);
                        }
                    }
                }
                if !extracted.is_empty() {
                    return format!("{tool_name}({})", extracted.join(", "));
                }
            }
        }
        for key in ["command", "cmd", "query", "url"] {
            if let Some(command) = map
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
            {
                let preview = utf8_prefix_by_bytes(command, 80).replace('\n', " ");
                return format!("{tool_name}({preview})");
            }
        }
    }
    tool_name.to_owned()
}

/// Retain an earlier diagnostic alongside the actual conclusion. Share the
/// existing excerpt budget equally only when neither side fits in its entirety.
fn failure_excerpt(anchor: &str, conclusion: &str) -> String {
    const BUDGET: usize = 220;
    const GAP: &str = " … ";
    let end = utf8_suffix_by_bytes(conclusion, BUDGET);
    if anchor.is_empty() || end.contains(anchor) {
        return end.replace(['\n', '\r'], " ");
    }
    if end.is_empty() {
        return utf8_prefix_by_bytes(anchor, BUDGET).to_owned();
    }
    let available = BUDGET - GAP.len();
    let start = utf8_prefix_by_bytes(anchor, available - conclusion.len().min(available / 2));
    let end = utf8_suffix_by_bytes(conclusion, available - start.len());
    format!("{start}{GAP}{end}").replace(['\n', '\r'], " ")
}

/// 100% successful, zero-wait `EpisodeBlock` synthesis. Covers user text,
/// assistant prose, tool-only assistant steps, sub-frame receipts and failed
/// tool receipts.
pub fn synthesize_deterministic_episode(
    episode_id: u64,
    frame_id: FrameId,
    seq_range: (SeqNo, SeqNo),
    spans: &[SpanRecord],
) -> EpisodeBlock {
    let mut narrative = String::with_capacity(1536);
    let mut touched = BTreeSet::new();
    let mut anchors = BTreeSet::new();
    let mut unresolved = Vec::new();
    let mut seen_unresolved = BTreeSet::new();

    for span in spans {
        match &span.role {
            SpanRole::User => {
                // Skip injected runtime boilerplate envelopes (`is_meta` user
                // wrappers like `<system_turn_context>`, `<archived_conversation_ledger>`,
                // `<compaction_handoff>`, and non-meta `<disclosed_tools>` /
                // mid-reply nonhuman injections) so deterministic fallback
                // preserves genuine user intent instead of meta noise.
                let trimmed = span.l1_stub_text.trim();
                if span.is_meta || is_runtime_boilerplate_user_text(trimmed) {
                    continue;
                }
                let excerpt = utf8_prefix_by_bytes(trimmed, 180).replace('\n', " ");
                if !excerpt.is_empty() && narrative.len() < 2600 {
                    let _ = write!(narrative, "[seq={} user] {}; ", span.seq_no, excerpt);
                }
            }
            SpanRole::Assistant | SpanRole::SubFrameReceipt { .. } => {
                let excerpt =
                    utf8_prefix_by_bytes(span.l1_stub_text.trim(), 160).replace('\n', " ");
                let mut call_briefs = Vec::with_capacity(span.tool_calls.len());
                for call in &span.tool_calls {
                    let brief = extract_tool_call_brief(
                        &call.name,
                        &call.arguments_l1_json,
                        &mut touched,
                        &mut anchors,
                    );
                    if call_briefs.last() != Some(&brief) {
                        call_briefs.push(brief);
                    }
                    scan_code_tokens(&call.arguments_l1_json, &mut touched, &mut anchors);
                }
                if narrative.len() < 2850 {
                    if !excerpt.is_empty() && !call_briefs.is_empty() {
                        let _ = write!(
                            narrative,
                            "[seq={} assistant] {} -> [{}]; ",
                            span.seq_no,
                            excerpt,
                            call_briefs.join(", ")
                        );
                    } else if !excerpt.is_empty() {
                        let _ = write!(narrative, "[seq={} assistant] {}; ", span.seq_no, excerpt);
                    } else if !call_briefs.is_empty() {
                        let _ = write!(
                            narrative,
                            "[seq={} tools] {}; ",
                            span.seq_no,
                            call_briefs.join(", ")
                        );
                    }
                }
            }
            SpanRole::ToolResult {
                tool_name,
                is_error,
                ..
            } if *is_error && unresolved.len() < 8 => {
                let (anchor, conclusion) = failure_evidence(span.seq_no, &span.l1_stub_text);
                if seen_unresolved.insert((tool_name, anchor, conclusion)) {
                    let error_excerpt = failure_excerpt(anchor, conclusion);
                    unresolved.push(format!(
                        "[seq={} tool_err:{}] {}",
                        span.seq_no, tool_name, error_excerpt
                    ));
                }
            }
            _ => {}
        }
        scan_code_tokens(&span.l1_stub_text, &mut touched, &mut anchors);
    }

    if narrative.is_empty() {
        narrative = format!(
            "Archived execution spans [seq={}..={}]; invoke recall_span for verbatim inspection.",
            seq_range.0, seq_range.1
        );
    }
    let narrative = clip_trimmed(&narrative, 3200);
    let unresolved_joined = unresolved.join(" | ");
    let token_cost = calibrated_token_count(&narrative)
        .saturating_add(calibrated_token_count(&unresolved_joined))
        .saturating_add(24);

    EpisodeBlock {
        episode_id,
        frame_id,
        covered_seq_range: seq_range,
        objective_narrative: narrative,
        pinned_decisions: Vec::new(),
        rejected_alternatives: Vec::new(),
        touched_files_and_symbols: touched.into_iter().collect(),
        unresolved_threads: unresolved,
        anchor_terms: anchors.into_iter().collect(),
        token_cost,
        origin: ArchiveOrigin::DeterministicFallback,
    }
}

/// 100% successful, zero-wait `EraBlock` (16-into-1) synthesis.
pub fn synthesize_deterministic_era(
    era_id: u64,
    frame_id: FrameId,
    ep_range: (u64, u64),
    episodes: &[EpisodeBlock],
) -> EraBlock {
    let mut summary = String::with_capacity(2048);
    let mut milestones = Vec::new();
    let mut seen_decisions = BTreeSet::new();
    let mut anchors = BTreeSet::new();
    let seq_start = episodes
        .first()
        .map(|episode| episode.covered_seq_range.0)
        .unwrap_or(0);
    let seq_end = episodes
        .last()
        .map(|episode| episode.covered_seq_range.1)
        .unwrap_or(0);

    for episode in episodes {
        let brief = clip_trimmed(&episode.objective_narrative, 160).replace('\n', " ");
        let _ = write!(
            summary,
            "[ep={} seq={}..={}] {}; ",
            episode.episode_id, episode.covered_seq_range.0, episode.covered_seq_range.1, brief
        );
        for decision in &episode.pinned_decisions {
            let norm = decision.trim().to_ascii_lowercase();
            if !norm.is_empty() && milestones.len() < 24 && seen_decisions.insert(norm) {
                milestones.push(clip_trimmed(
                    &format!("[ep={}] {}", episode.episode_id, decision.trim()),
                    320,
                ));
            }
        }
        for anchor in &episode.anchor_terms {
            if anchors.len() < 48 {
                anchors.insert(anchor.to_ascii_lowercase());
            }
        }
    }

    let era_summary = clip_trimmed(&summary, 3600);
    let token_cost = calibrated_token_count(&era_summary).saturating_add(24);

    EraBlock {
        era_id,
        frame_id,
        covered_episode_range: ep_range,
        covered_seq_range: (seq_start, seq_end),
        macro_summary: era_summary,
        global_milestones: milestones,
        anchor_terms: anchors.into_iter().collect(),
        token_cost,
        origin: ArchiveOrigin::DeterministicFallback,
    }
}

#[cfg(test)]
mod tests {
    use super::super::l1_skeleton::{build_l1_content_stub, compact_tool_arguments_json};
    use super::super::span_ledger::ToolCallSpec;
    use super::*;

    fn assistant_with_calls(calls: Vec<(&str, &str, &str)>) -> SpanRecord {
        let tool_calls: Vec<ToolCallSpec> = calls
            .into_iter()
            .map(|(id, name, arguments)| ToolCallSpec {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments_json: arguments.to_owned(),
                arguments_l1_json: compact_tool_arguments_json(arguments, 1),
            })
            .collect();
        let mut span = SpanRecord {
            owner_user_id: 11,
            seq_no: 1,
            frame_id: FrameId(0),
            turn_group_id: super::super::span_ledger::TurnGroupId(1),
            role: SpanRole::Assistant,
            is_meta: false,
            reasoning_blocks: Vec::new(),
            content_text: String::new(),
            content_bytes: None,
            images: Vec::new(),
            videos: Vec::new(),
            l0_recalled_attachment: None,
            content_sha256: [7; 32],
            tool_calls,
            lineage_key: super::super::span_ledger::LineageKey::None,
            raw_token_cost: 10,
            l1_stub_text: String::new(),
            l1_token_cost: 0,
            created_at_ms: 1,
        };
        span.l1_stub_text = build_l1_content_stub(
            span.seq_no,
            &span.role,
            &span.content_text,
            &span.content_sha256,
        );
        span
    }

    #[test]
    fn a_tool_only_round_survives_deterministic_synthesis() {
        let span = assistant_with_calls(vec![
            (
                "c1",
                "write_file",
                r#"{"path":"packages/tofu-db/src/embed_ffi.rs","content":"x"}"#,
            ),
            ("c2", "run_command", r#"{"command":"cargo test"}"#),
        ]);
        let episode = synthesize_deterministic_episode(3, FrameId(0), (1, 1), &[span]);
        assert!(episode
            .objective_narrative
            .contains("packages/tofu-db/src/embed_ffi.rs"));
        assert!(episode.objective_narrative.contains("cargo test"));
        assert_eq!(episode.origin, ArchiveOrigin::DeterministicFallback);
        assert!(!episode.objective_narrative.is_empty());
    }

    #[test]
    fn failed_results_become_unresolved_threads() {
        let mut span = assistant_with_calls(Vec::new());
        span.seq_no = 2;
        span.role = SpanRole::ToolResult {
            tool_call_id: "c1".into(),
            tool_name: "run_command".into(),
            is_error: true,
        };
        span.content_text = "error: could not compile".into();
        span.l1_stub_text = "error: could not compile".into();
        let episode = synthesize_deterministic_episode(1, FrameId(0), (2, 2), &[span]);
        assert!(episode
            .unresolved_threads
            .iter()
            .any(|thread| thread.contains("run_command")));
    }

    #[test]
    fn ptc_execute_calls_and_code_surface_in_fallback_and_skip_boilerplate_user_wrappers() {
        let mut disclosed = assistant_with_calls(Vec::new());
        disclosed.seq_no = 1;
        disclosed.role = SpanRole::User;
        disclosed.is_meta = false;
        disclosed.content_text = "<disclosed_tools>read_file, edit_file</disclosed_tools>".into();
        disclosed.l1_stub_text = disclosed.content_text.clone();

        let mut mid_reply = assistant_with_calls(Vec::new());
        mid_reply.seq_no = 2;
        mid_reply.role = SpanRole::User;
        mid_reply.is_meta = false;
        mid_reply.content_text =
            "[Mid-reply context injection (nonhuman system notification)] worker done".into();
        mid_reply.l1_stub_text = mid_reply.content_text.clone();

        let mut real_user = assistant_with_calls(Vec::new());
        real_user.seq_no = 3;
        real_user.role = SpanRole::User;
        real_user.is_meta = false;
        real_user.content_text = "Fix the context ledger sweep bug".into();
        real_user.l1_stub_text = real_user.content_text.clone();

        let mut ptc_batch = assistant_with_calls(vec![(
            "c_batch",
            "execute",
            r#"{"calls":[{"name":"read_file","arguments":{"path":"src/reconcile_watermarks.rs"}},{"name":"git_diff","arguments":{"path":"src/ops.rs"}}]}"#,
        )]);
        ptc_batch.seq_no = 4;

        let mut ptc_code = assistant_with_calls(vec![(
            "c_code",
            "execute",
            r#"{"code":"const s = tools.invoke('get_project_workers', {}); const r = tools.call(\"read_file\", {path: 'docs/CONTEXT_COMPACTION.md'});"}"#,
        )]);
        ptc_code.seq_no = 5;

        let episode = synthesize_deterministic_episode(
            7,
            FrameId(0),
            (1, 5),
            &[disclosed, mid_reply, real_user, ptc_batch, ptc_code],
        );
        assert!(
            !episode.objective_narrative.contains("<disclosed_tools>"),
            "disclosed_tools wrapper must not pollute narrative: {}",
            episode.objective_narrative
        );
        assert!(
            !episode
                .objective_narrative
                .contains("Mid-reply context injection"),
            "nonhuman mid-reply wrapper must not pollute narrative: {}",
            episode.objective_narrative
        );
        assert!(episode
            .objective_narrative
            .contains("Fix the context ledger sweep bug"));
        assert!(
            episode
                .objective_narrative
                .contains("execute(read_file(src/reconcile_watermarks.rs), git_diff(src/ops.rs))"),
            "PTC calls[] must surface concrete inner tools: {}",
            episode.objective_narrative
        );
        assert!(
            episode
                .objective_narrative
                .contains("execute(get_project_workers, read_file)"),
            "PTC code snippet must surface invoked tools: {}",
            episode.objective_narrative
        );
        assert!(episode
            .touched_files_and_symbols
            .iter()
            .any(|p| p == "src/reconcile_watermarks.rs"));
        assert!(episode
            .touched_files_and_symbols
            .iter()
            .any(|p| p == "docs/CONTEXT_COMPACTION.md"));
    }

    #[test]
    fn era_synthesis_is_deterministic_and_bounded() {
        let episode = |id: u64| EpisodeBlock {
            episode_id: id,
            frame_id: FrameId(0),
            covered_seq_range: (id * 10, id * 10 + 9),
            objective_narrative: format!("episode {id} touched src/lib.rs"),
            pinned_decisions: vec![format!("decision {id}")],
            rejected_alternatives: Vec::new(),
            touched_files_and_symbols: vec!["src/lib.rs".into()],
            unresolved_threads: Vec::new(),
            anchor_terms: vec!["lib".into()],
            token_cost: 100,
            origin: ArchiveOrigin::AsyncModelSummary,
        };
        let episodes: Vec<EpisodeBlock> = (1..=16).map(episode).collect();
        let first = synthesize_deterministic_era(1, FrameId(0), (1, 16), &episodes);
        let second = synthesize_deterministic_era(1, FrameId(0), (1, 16), &episodes);
        assert_eq!(first, second);
        assert_eq!(first.covered_seq_range, (10, 169));
        assert!(first.macro_summary.len() <= 3600);
        assert!(first.global_milestones.len() <= 24);
    }
}
