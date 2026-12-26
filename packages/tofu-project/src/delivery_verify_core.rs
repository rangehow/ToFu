//! Pure-Rust Git object maintenance, canonical delivery receipt predicates, and
//! delivery commit-message formatting helpers.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{ProjectError, ProjectResult};

// ═══════════════════════════════════════════════════════════════════════════
//  Git object maintenance
// ═══════════════════════════════════════════════════════════════════════════

pub fn gom_parse_object_counts(stdout: &str) -> Map<String, Value> {
    let mut counts = Map::new();
    for line in stdout.lines() {
        if let Some((key, val)) = line.split_once(':') {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = trimmed.parse::<i64>() {
                    counts.insert(key.to_owned(), json!(n));
                }
            }
        }
    }
    counts
}

pub fn gom_format_counts(label: &str, counts: &Value) -> String {
    let g = |k: &str| counts.get(k).and_then(Value::as_i64).unwrap_or(0);
    format!(
        "{label}: loose={} loose_kib={} packs={} pack_kib={} garbage={}",
        g("count"),
        g("size"),
        g("packs"),
        g("size-pack"),
        g("garbage")
    )
}

fn split_graph_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:commit-graph-chain|graph-[0-9a-f]{40,64}\.graph)$").expect("valid regex")
    })
}

pub fn gom_remove_unused_commit_graph(common_dir: &str) -> ProjectResult<Vec<String>> {
    let common = Path::new(common_dir);
    let info = common.join("objects").join("info");
    let split = info.join("commit-graphs");
    let mut files = vec![info.join("commit-graph")];
    if split.is_dir() {
        if let Ok(rd) = fs::read_dir(&split) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if split_graph_re().is_match(&name) {
                    files.push(entry.path());
                }
            }
        }
    }
    let mut removed = Vec::new();
    for path in files {
        if path.is_file() {
            fs::remove_file(&path)
                .map_err(|e| ProjectError::os(format!("unlink {}: {e}", path.display())))?;
            let rel = path
                .strip_prefix(common)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            removed.push(rel);
        }
    }
    if split.is_dir() {
        let empty = fs::read_dir(&split)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = fs::remove_dir(&split);
        }
    }
    Ok(removed)
}

pub fn gom_format_report(
    counts: &Value,
    worktrees_stdout: &str,
    prune_stdout: &str,
    expiry: &str,
    graph_status: &str,
    shallow: bool,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(4);
    lines.push(gom_format_counts("objects", counts));
    let worktrees: Vec<&str> = worktrees_stdout
        .split("\n\n")
        .filter(|entry| entry.starts_with("worktree "))
        .collect();
    let missing = worktrees
        .iter()
        .filter(|entry| entry.contains("\nprunable "))
        .count();
    lines.push(format!(
        "worktrees: {} (directory missing, still kept as roots: {})",
        worktrees.len(),
        missing
    ));
    let candidates: Vec<&str> = prune_stdout.split_whitespace().collect();
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for kind in candidates.iter().skip(1).step_by(2) {
        if let Some(slot) = kinds.iter_mut().find(|(k, _)| k == kind) {
            slot.1 += 1;
        } else {
            kinds.push(((*kind).to_owned(), 1));
        }
    }
    let kinds_repr = format!(
        "{{{}}}",
        kinds
            .iter()
            .map(|(k, v)| format!("'{k}': {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    lines.push(format!(
        "prune --expire={expiry} would remove {} loose objects {kinds_repr}",
        candidates.len() / 2
    ));
    let shallow_note = if shallow {
        " (shallow repository: --apply removes it, Git cannot use it)"
    } else {
        ""
    };
    lines.push(format!("commit-graph: {graph_status}{shallow_note}"));
    lines
}

// ═══════════════════════════════════════════════════════════════════════════
//  Canonical delivery predicate & commit message formatting
// ═══════════════════════════════════════════════════════════════════════════

pub fn del_canonical_delivery(origin: &Value) -> bool {
    let Some(rec) = origin.get("delivery").and_then(Value::as_object) else {
        return false;
    };
    if rec.get("state").and_then(Value::as_str) != Some("delivered") {
        return false;
    }
    if rec.get("publicationMode").and_then(Value::as_str) != Some("working_tree")
        || rec.get("phase").and_then(Value::as_str) == Some("no_changes")
    {
        return true;
    }
    let Some(ack) = origin.get("deliveryCheckpoint").and_then(Value::as_object) else {
        return false;
    };
    if ack.contains_key("schema") {
        return false;
    }
    let status = ack.get("status").and_then(Value::as_str).unwrap_or("");
    matches!(status, "no_changes" | "disabled")
        || (status == "committed"
            && ack
                .get("commitSha")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()))
}

pub fn tdd_delivery_commit_message(
    row: &Value,
    log_stdout: &str,
    checkpoint: &str,
    assignment_key: &str,
) -> String {
    let subjects: Vec<&str> = log_stdout
        .lines()
        .rev()
        .filter(|s| !s.is_empty() && !s.starts_with("Tofu checkpoint: "))
        .collect();
    let task_id = row.get("task_id").and_then(Value::as_str).unwrap_or("");
    let mut lines: Vec<String> = if subjects.len() == 1 {
        vec![subjects[0].to_owned()]
    } else {
        let mut l = vec![format!("Deliver reviewed project work {task_id}")];
        if !subjects.is_empty() {
            l.push(String::new());
            for s in subjects {
                l.push(format!("- {s}"));
            }
        }
        l
    };
    let origin = row.get("origin").and_then(Value::as_object);
    let binding = origin
        .and_then(|o| o.get(assignment_key))
        .and_then(Value::as_object);
    let assignment = binding
        .and_then(|b| b.get("assignmentId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    lines.push(String::new());
    lines.push(format!("Tofu-Task: {task_id}"));
    lines.push(format!("Tofu-Checkpoint: {checkpoint}"));
    if !assignment.is_empty() {
        lines.push(format!("Tofu-Assignment: {assignment}"));
    }
    let owner_conv = [
        row.get("conversation_id").and_then(Value::as_str),
        origin
            .and_then(|o| o.get("conversationId"))
            .and_then(Value::as_str),
        binding
            .and_then(|b| b.get("leadConversationId"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .find(|s| !s.is_empty())
    .unwrap_or("")
    .trim();
    if !owner_conv.is_empty() {
        lines.push(format!("Tofu-Lane-Owner: {owner_conv}"));
    }
    let owner_uid = row
        .get("user_id")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if owner_uid > 0 {
        lines.push(format!("Tofu-Lane-User-Id: {owner_uid}"));
    }
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gom_counts_and_report_format_correctly() {
        let counts = gom_parse_object_counts(
            "count: 120\nsize: 480\nin-pack: 5000\npacks: 3\nsize-pack: 12000\n",
        );
        assert_eq!(counts["count"], 120);
        assert_eq!(counts["packs"], 3);
        let formatted = gom_format_counts("before", &Value::Object(counts.clone()));
        assert_eq!(
            formatted,
            "before: loose=120 loose_kib=480 packs=3 pack_kib=12000 garbage=0"
        );
        let report = gom_format_report(
            &Value::Object(counts),
            "worktree /a\nHEAD abc\n\nworktree /b\nprunable missing\n",
            "abc123 blob\ndef456 commit\n",
            "14.days.ago",
            "present",
            true,
        );
        assert_eq!(report.len(), 4);
        assert!(report[1].contains("worktrees: 2"));
        assert!(report[2].contains("would remove 2 loose objects"));
        assert!(report[3].contains("shallow repository"));
    }

    #[test]
    fn canonical_delivery_and_commit_message_format_correctly() {
        assert!(!del_canonical_delivery(&json!({})));
        assert!(del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "committed"}
        })));
        assert!(!del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "working_tree"}
        })));
        assert!(del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "working_tree"},
            "deliveryCheckpoint": {"status": "committed", "commitSha": "deadbeef"}
        })));

        let msg = tdd_delivery_commit_message(
            &json!({
                "task_id": "t1",
                "conversation_id": "conv-1",
                "user_id": 7,
                "origin": {"asgn": {"assignmentId": "asgn-1"}}
            }),
            "Fix bug\nTofu checkpoint: tmp\n",
            "abc123",
            "asgn",
        );
        assert!(msg.starts_with("Fix bug\n\nTofu-Task: t1\n"));
        assert!(msg.contains("Tofu-Assignment: asgn-1"));
        assert!(msg.contains("Tofu-Lane-Owner: conv-1"));
        assert!(msg.contains("Tofu-Lane-User-Id: 7"));
    }
}
