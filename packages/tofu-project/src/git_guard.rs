//! Pure-Rust port of the pure classification, ack-extraction, force-delete
//! branch-name parsing, structured diagnostics, and refusal-formatting logic
//! from `packages/tofu-project/src`.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::git_classify::{
    classify_git_invocation, git_apply_option_evidence, git_command_words, git_guard_classify,
    git_integration_option_evidence, git_invocation_parts, git_worktree_lifecycle,
};
use crate::git_scope::git_metadata_mutation_mode;
use crate::shell_lex::{
    env_assignment_guard_re, shell_words, split_pipeline, unwrap_command_parts,
};
use crate::shlex_compat::posix_basename;

pub const ACK_ENV_VAR: &str = "TOFU_GIT_ACK";
pub const DIAGNOSTIC_SEGMENTS: usize = 16;

fn ack_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z0-9_-]{4,64}\z").expect("ack_token_re"))
}

pub fn automatic_receipt_eligible(command: &str, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    if git_guard_classify(command, true).is_none() {
        return false;
    }
    for segment in split_pipeline(command) {
        let mut words: Vec<String> = shell_words(&segment, false, false)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.text)
            .collect();
        while words
            .first()
            .is_some_and(|w| env_assignment_guard_re().is_match(w))
        {
            words.remove(0);
        }
        words = git_command_words(&words);
        if words.is_empty() || posix_basename(&words[0]) != "git" {
            continue;
        }
        if let Some((sub, rest)) = git_invocation_parts(&words[1..]) {
            if sub == "worktree" {
                if let Some(lc) = git_worktree_lifecycle(&rest) {
                    if lc.forced {
                        return false;
                    }
                }
            }
        }
    }
    true
}

pub fn extract_ack(command: &str) -> Option<String> {
    if command.is_empty() || !command.contains(ACK_ENV_VAR) {
        return None;
    }
    let prefix = format!("{ACK_ENV_VAR}=");
    for seg in split_pipeline(command) {
        for word in shell_words(&seg, false, false).unwrap_or_default() {
            let text = word.text;
            if !text.contains('=') {
                break;
            }
            if let Some(token) = text.strip_prefix(&prefix) {
                return ack_token_re().is_match(token).then(|| token.to_owned());
            }
            if !env_assignment_guard_re().is_match(&text) {
                break;
            }
        }
    }
    None
}

fn force_deleted_branch_names(segment_words: &[String]) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for word in segment_words {
        if matches!(word.as_str(), "-D" | "-f" | "--force" | "--delete") {
            continue;
        }
        if word.starts_with('-') {
            return None;
        }
        names.push(word.clone());
    }
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// Extract the branch names from every `git branch -D ...` segment of `command`.
/// Returns `None` if ANY segment is not a plain force-delete shape, or if `command`
/// has no force-delete segments at all.
pub fn extract_force_delete_branches(command: &str) -> Option<Vec<String>> {
    let mut all_names = Vec::new();
    let mut saw_force_delete = false;
    for segment in split_pipeline(command) {
        let mut words: Vec<String> = shell_words(&segment, false, false)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.text)
            .collect();
        while words
            .first()
            .is_some_and(|w| env_assignment_guard_re().is_match(w))
        {
            if words[0].starts_with("GIT_") {
                return None;
            }
            words.remove(0);
        }
        words = unwrap_command_parts(&words);
        if words.is_empty() || posix_basename(&words[0]) != "git" {
            return None;
        }
        let sub_words = &words[1..];
        let mut index = 0usize;
        while index < sub_words.len() {
            let tok = sub_words[index].as_str();
            if tok != "-C"
                && (tok.starts_with("-c")
                    || tok.starts_with("--git-dir")
                    || tok.starts_with("--work-tree")
                    || tok.starts_with("--namespace")
                    || tok.starts_with("--exec-path")
                    || tok.starts_with("--config-env"))
            {
                return None;
            }
            if matches!(
                tok,
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
            ) {
                index += 2;
                continue;
            }
            if tok.starts_with("--") && tok.contains('=') {
                index += 1;
                continue;
            }
            if tok.starts_with('-') {
                return None;
            }
            break;
        }
        if sub_words.get(index).map(String::as_str) != Some("branch") {
            return None;
        }
        let names = force_deleted_branch_names(&sub_words[index + 1..])?;
        all_names.extend(names);
        saw_force_delete = true;
    }
    saw_force_delete.then_some(all_names)
}

fn operation_diagnostic(
    verb: &str,
    args: &[String],
) -> (&'static str, Vec<&'static str>, &'static str) {
    let metadata_mode = git_metadata_mutation_mode(verb, args);
    if verb == "worktree" {
        if let Some(lc) = git_worktree_lifecycle(args) {
            return (
                if lc.forced {
                    "forced_worktree_retirement"
                } else {
                    "worktree_retirement"
                },
                vec!["target_worktree", "worktree_metadata"],
                if lc.forced {
                    "verify_target_ownership_and_discarded_content"
                } else {
                    "inspect_target_activity"
                },
            );
        }
    }
    if verb == "reset" {
        if metadata_mode == Some("soft_reset") {
            return (
                "head_rewrite",
                vec!["refs", "operation_state"],
                "inspect_head_and_task_ownership",
            );
        }
        return (
            "index_or_worktree_reset",
            vec!["refs", "index", "worktree"],
            "preserve_uncommitted_work",
        );
    }
    if verb == "restore" {
        if metadata_mode == Some("staged_restore") {
            return (
                "staged_content_removal",
                vec!["index"],
                "preserve_shared_index",
            );
        }
        return (
            "index_or_worktree_restore",
            vec!["index", "worktree"],
            "inspect_target_paths",
        );
    }
    match verb {
        "clean" => (
            "untracked_deletion",
            vec!["untracked_worktree"],
            "preview_deletion_first",
        ),
        "stash" => (
            "stash_mutation",
            vec!["stash_refs", "index", "worktree"],
            "do_not_stash_shared_work",
        ),
        "merge" | "cherry-pick" | "revert" | "rebase" | "am" => (
            "integration_recovery_or_strategy",
            vec!["operation_state", "refs", "index", "worktree"],
            "inspect_operation_ownership",
        ),
        "branch" | "tag" | "update-ref" | "symbolic-ref" | "replace" | "reflog" => (
            "reference_mutation",
            vec!["refs"],
            "inspect_reference_reachability",
        ),
        "push" | "fetch" => (
            "forced_or_pruning_reference_update",
            vec!["refs", "remote_refs"],
            "inspect_reference_and_remote_authority",
        ),
        "commit" => (
            "history_rewrite",
            vec!["refs", "index"],
            "preserve_shared_index",
        ),
        "apply" => (
            "partial_or_extended_patch_application",
            vec!["index", "worktree"],
            "preflight_reviewed_patch",
        ),
        _ => (
            "checkout_mutation",
            vec!["refs", "index", "worktree"],
            "inspect_target_and_task_ownership",
        ),
    }
}

fn dedupe_cap16(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

pub fn command_diagnostics(command: &str, enabled: bool) -> Value {
    let mut segments: Vec<Value> = Vec::new();
    let mut omitted = 0usize;
    for (idx, segment) in split_pipeline(command).into_iter().enumerate() {
        let number = idx + 1;
        let mut words: Vec<String> = shell_words(&segment, false, false)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.text)
            .collect();
        while words
            .first()
            .is_some_and(|w| env_assignment_guard_re().is_match(w))
        {
            words.remove(0);
        }
        words = git_command_words(&words);
        if words.is_empty() || posix_basename(&words[0]) != "git" {
            continue;
        }
        let parsed = git_invocation_parts(&words[1..]);
        let classification = classify_git_invocation(&words[1..], false);
        if matches!(classification, Some("readonly" | "safe_write")) {
            continue;
        }
        let (raw_verb, args) = parsed.unwrap_or_else(|| ("git".to_owned(), Vec::new()));
        let (verb, reason, effects, action) = if classification == Some("tree_destroying") {
            let (r, e, a) = operation_diagnostic(&raw_verb, &args);
            (raw_verb, r, e, a)
        } else {
            let safe_verb = if matches!(
                raw_verb.as_str(),
                "merge" | "cherry-pick" | "revert" | "apply" | "clean"
            ) {
                raw_verb
            } else {
                "git".to_owned()
            };
            (
                safe_verb,
                "unresolved_syntax_or_external_execution",
                vec!["unresolved"],
                "inspect_syntax_and_request_approval",
            )
        };
        if segments.len() < DIAGNOSTIC_SEGMENTS {
            let mut entry = serde_json::Map::new();
            entry.insert("segment".into(), json!(number));
            entry.insert("verb".into(), json!(verb));
            entry.insert(
                "classification".into(),
                json!(classification.unwrap_or("unknown")),
            );
            entry.insert("reasonCode".into(), json!(reason));
            entry.insert("effects".into(), json!(effects));
            entry.insert("nextAction".into(), json!(action));
            if matches!(verb.as_str(), "merge" | "cherry-pick" | "revert") {
                let ev = git_integration_option_evidence(&verb, &args);
                entry.insert("riskyOptions".into(), json!(dedupe_cap16(ev.risky_options)));
                entry.insert(
                    "hasUnknownOptions".into(),
                    json!(!ev.unknown_options.is_empty()),
                );
                entry.insert(
                    "hasExternalExecution".into(),
                    json!(!ev.external_options.is_empty()),
                );
            } else if verb == "apply" {
                let ev = git_apply_option_evidence(&args);
                entry.insert("riskyOptions".into(), json!(dedupe_cap16(ev.risky_options)));
            }
            segments.push(Value::Object(entry));
        } else {
            omitted += 1;
        }
    }
    let overall_cls = if enabled {
        git_guard_classify(command, false).unwrap_or("unknown")
    } else {
        "unknown"
    };
    json!({
        "source": "git_guard",
        "classification": overall_cls,
        "segments": segments,
        "omittedSegments": omitted,
        "automaticReceiptEligible": automatic_receipt_eligible(command, enabled),
    })
}

pub fn refusal_diagnostics(command: &str, enabled: bool) -> Value {
    let mut ev = command_diagnostics(command, enabled);
    if let Some(obj) = ev.as_object_mut() {
        let syntax_known = obj
            .get("automaticReceiptEligible")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        obj.insert("syntaxFullyKnown".into(), json!(syntax_known));
        obj.insert("automaticReceiptEligible".into(), json!(false));
        obj.insert("execution".into(), json!("not_started"));
        obj.insert("evidenceLevel".into(), json!("advisory_presence_only"));
        obj.insert(
            "nextActions".into(),
            json!([
                "inspect_status_and_staged_diff",
                "preserve_other_tasks_work",
                "evaluate_reviewed_path_integration",
            ]),
        );
    }
    ev
}

fn peer_label(peer: &Value) -> String {
    let get_nonempty = |k: &str| {
        peer.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let conv_id = get_nonempty("convId").unwrap_or("?");
    let agent_id = get_nonempty("agentId").unwrap_or("(main)");
    let identity = format!("convId={conv_id} agentId={agent_id}");
    let mut label = match get_nonempty("title") {
        Some(title) => format!("{title} [{identity}]"),
        None => identity,
    };
    let detail = match get_nonempty("currentFile") {
        Some(cf) => format!("reported currentFile={cf}"),
        None => get_nonempty("statusLabel").unwrap_or("").to_owned(),
    };
    if !detail.is_empty() {
        label.push_str(&format!(" — reported presence: {detail}"));
    }
    if let Some(cr) = get_nonempty("checkoutRoot") {
        label.push_str(&format!(" — checkout root: {cr}"));
    }
    label
}

pub fn format_refusal(
    command: &str,
    peers: &[Value],
    roots: Option<&[String]>,
    enabled: bool,
) -> String {
    let evidence = refusal_diagnostics(command, enabled);
    let mut lines: Vec<String> = vec![
        "[git-guard] REFUSED before execution: a flagged segment mutates Git state. Conservative project-presence policy applies to that operation, not ordinary integration elsewhere in the command.".into(),
        "Source: git_guard (not Git stderr or a confirmed writer-lock conflict).".into(),
    ];
    if let Some(segs) = evidence.get("segments").and_then(Value::as_array) {
        for seg in segs {
            let num = seg.get("segment").and_then(Value::as_u64).unwrap_or(0);
            let verb = seg.get("verb").and_then(Value::as_str).unwrap_or("git");
            let reason = seg.get("reasonCode").and_then(Value::as_str).unwrap_or("");
            let effects: Vec<&str> = seg
                .get("effects")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let next_act = seg.get("nextAction").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "Trigger segment {num}: git {verb}; reason={reason}; nativeEffects={}; nextAction={next_act}",
                effects.join(",")
            ));
            if let Some(risky) = seg.get("riskyOptions").and_then(Value::as_array) {
                let rlist: Vec<&str> = risky.iter().filter_map(Value::as_str).collect();
                if !rlist.is_empty() {
                    lines.push(format!("  Risk options: {}", rlist.join(", ")));
                }
            }
        }
    }
    let omitted = evidence
        .get("omittedSegments")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if omitted > 0 {
        lines.push(format!("Additional diagnostic segments omitted: {omitted}"));
    }
    let roots_slice = roots.unwrap_or(&[]);
    for root in roots_slice.iter().take(8) {
        let raw_label = if root.is_empty() {
            "(unresolved)"
        } else {
            root.as_str()
        };
        let truncated: String = raw_label.chars().take(512).collect();
        let clean = truncated.replace('\n', "\\n").replace('\r', "\\r");
        lines.push(format!("Checkout root: {clean}"));
    }
    if roots_slice.len() > 8 {
        lines
            .push("Additional checkout roots omitted from text; all targets still checked.".into());
    }
    if roots_slice.is_empty() {
        lines.push("Checkout root: (not supplied by caller)".into());
    }
    lines.push("Active project presence (not confirmed writers):".into());
    for peer in peers.iter().take(5) {
        let truncated: String = peer_label(peer).chars().take(1024).collect();
        let encoded = serde_json::to_string(&truncated).unwrap_or_else(|_| "\"\"".into());
        lines.push(format!("  - {encoded}"));
    }
    if peers.len() > 5 {
        lines.push(format!("  - … and {} more", peers.len() - 5));
    }
    lines.extend([
        "Presence is not evidence of an actual writer lock/lease or a file conflict. Reported files are incomplete activity hints, not a safe write set; this operation may overwrite working files or change refs/history that peers rely on.".into(),
        "Next: inspect git status --porcelain and git diff --cached; inspect current content of task target paths. Peer names or online status do not establish file ownership.".into(),
        "For task integration, ordinary merge/cherry-pick do not require project-wide idle. Remove an unnecessary stash/abort step from the plan; this does not authorize the flagged operation or erase command dependencies. Submit intended ordinary integration for its own admission.".into(),
        "A refusal applies only to the flagged segment. Read-only or non-Git work elsewhere in the command (e.g. running tests or inspections) is unaffected: re-issue that part on its own, without the refused wrapper, in a new call. Never treat this refusal as a reason to stop the task.".into(),
        "If Git itself refuses because unrelated changes are staged, preserve them. Only after current-content checks and patch preflight, consider reviewed-path integration and git commit --only -- <reviewed-paths>; verify unrelated staged blob hashes are unchanged and rerun tests. Do not add -A to capture another task's work.".into(),
        "For abort/quit, inspect operation state and task ownership first; never use an unrelated abort as cleanup. Preview deletion with dry-run rather than forcing deletion as a diagnostic.".into(),
        "If the SAME risky operation is essential, wait for target preconditions or use a separately authorized isolated worktree. Do not repeatedly retry an unchanged command.".into(),
        "Acknowledgement tokens cannot override active project presence. Committing or stashing shared work does not clear this presence refusal. Do not disable the guard, delete locks, clear the index or force overwrite.".into(),
    ]);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_ack_validates_position_and_token_syntax() {
        assert_eq!(extract_ack("git status"), None);
        assert_eq!(
            extract_ack("TOFU_GIT_ACK=abcd_1234 git reset --hard HEAD"),
            Some("abcd_1234".into())
        );
        assert_eq!(
            extract_ack("FOO=bar TOFU_GIT_ACK=valid-token git clean -fd"),
            Some("valid-token".into())
        );
        // Too short (<4 chars) or invalid chars rejected
        assert_eq!(extract_ack("TOFU_GIT_ACK=abc git reset --hard"), None);
        assert_eq!(extract_ack("TOFU_GIT_ACK=bad!tok git reset --hard"), None);
        // Only leading env assignments are scanned, not arguments after command name
        assert_eq!(extract_ack("echo TOFU_GIT_ACK=valid_tok"), None);
    }

    #[test]
    fn extract_force_delete_branches_accepts_plain_shapes_and_refuses_overrides() {
        assert_eq!(
            extract_force_delete_branches("git branch -D feat-1 feat-2"),
            Some(vec!["feat-1".into(), "feat-2".into()])
        );
        assert_eq!(
            extract_force_delete_branches(
                "git -C /repo branch --delete --force old && git branch -D old2"
            ),
            Some(vec!["old".into(), "old2".into()])
        );
        // Mixed non-delete segment, GIT_* env, -c config override, or unknown flag returns None
        assert_eq!(
            extract_force_delete_branches("git branch -D feat && git status"),
            None
        );
        assert_eq!(
            extract_force_delete_branches("GIT_DIR=/x git branch -D feat"),
            None
        );
        assert_eq!(
            extract_force_delete_branches("git -c core.bare=true branch -D feat"),
            None
        );
        assert_eq!(
            extract_force_delete_branches("git branch -D --remote origin/feat"),
            None
        );
        assert_eq!(extract_force_delete_branches("git branch -D"), None);
    }

    #[test]
    fn automatic_receipt_eligible_and_diagnostics_cover_all_verbs_and_caps() {
        assert!(!automatic_receipt_eligible("git status", false));
        assert!(automatic_receipt_eligible("git status", true));
        assert!(automatic_receipt_eligible(
            "git worktree remove /tmp/wt",
            true
        ));
        // Forced worktree retirement is NOT automatically receipt-eligible
        assert!(!automatic_receipt_eligible(
            "git worktree remove --force /tmp/wt",
            true
        ));
        // Unknown syntax is not eligible
        assert!(!automatic_receipt_eligible("git status > out.txt", true));

        let diag = command_diagnostics(
            "git status && git reset --soft HEAD~1 && git restore --staged -- a.rs && git restore a.rs && git clean -fd && git merge --abort && git apply --reject p.diff && git worktree remove --force /tmp/wt",
            true,
        );
        assert_eq!(diag["source"], "git_guard");
        assert_eq!(diag["classification"], "tree_destroying");
        assert_eq!(diag["automaticReceiptEligible"], false);
        let segs = diag["segments"].as_array().unwrap();
        // git status is readonly and skipped from flagged segments
        assert_eq!(segs.len(), 7);
        assert_eq!(segs[0]["verb"], "reset");
        assert_eq!(segs[0]["reasonCode"], "head_rewrite");
        assert_eq!(segs[1]["verb"], "restore");
        assert_eq!(segs[1]["reasonCode"], "staged_content_removal");
        assert_eq!(segs[2]["verb"], "restore");
        assert_eq!(segs[2]["reasonCode"], "index_or_worktree_restore");
        assert_eq!(segs[3]["verb"], "clean");
        assert_eq!(segs[3]["reasonCode"], "untracked_deletion");
        assert_eq!(segs[4]["verb"], "merge");
        assert_eq!(segs[4]["riskyOptions"], json!(["--abort"]));
        assert_eq!(segs[5]["verb"], "apply");
        assert_eq!(segs[5]["riskyOptions"], json!(["--reject"]));
        assert_eq!(segs[6]["verb"], "worktree");
        assert_eq!(segs[6]["reasonCode"], "forced_worktree_retirement");

        // Segment truncation at DIAGNOSTIC_SEGMENTS (16) reports omittedSegments
        let many = (0..20)
            .map(|_| "git clean -fd")
            .collect::<Vec<_>>()
            .join(" && ");
        let capped = command_diagnostics(&many, true);
        assert_eq!(
            capped["segments"].as_array().unwrap().len(),
            DIAGNOSTIC_SEGMENTS
        );
        assert_eq!(capped["omittedSegments"], 4);

        // refusal_diagnostics always sets automaticReceiptEligible=false and preserves syntaxFullyKnown
        let refusal = refusal_diagnostics("git reset --hard HEAD", true);
        assert_eq!(refusal["automaticReceiptEligible"], false);
        assert_eq!(refusal["syntaxFullyKnown"], true);
        assert_eq!(refusal["execution"], "not_started");
        assert_eq!(refusal["evidenceLevel"], "advisory_presence_only");
    }

    #[test]
    fn format_refusal_renders_segments_roots_peers_and_overflow_notices() {
        let peers: Vec<Value> = (0..7)
            .map(|i| {
                json!({
                    "convId": format!("conv-{i}"),
                    "agentId": format!("agent-{i}"),
                    "title": format!("Task {i}"),
                    "currentFile": format!("src/f{i}.rs"),
                    "checkoutRoot": "/repo/main"
                })
            })
            .collect();
        let roots: Vec<String> = (0..10).map(|i| format!("/repo/wt-{i}\nline")).collect();
        let text = format_refusal(
            "git merge --abort && git reset --hard HEAD",
            &peers,
            Some(&roots),
            true,
        );
        assert!(text.contains("[git-guard] REFUSED before execution"));
        assert!(text.contains("Trigger segment 1: git merge"));
        assert!(text.contains("Risk options: --abort"));
        assert!(text.contains("Trigger segment 2: git reset"));
        assert!(text.contains("Checkout root: /repo/wt-0\\nline"));
        assert!(text.contains("Additional checkout roots omitted from text"));
        assert!(text.contains("Task 0 [convId=conv-0 agentId=agent-0]"));
        assert!(text.contains("… and 2 more"));

        let no_roots = format_refusal("git stash pop", &[], None, false);
        assert!(no_roots.contains("Checkout root: (not supplied by caller)"));
    }
}
