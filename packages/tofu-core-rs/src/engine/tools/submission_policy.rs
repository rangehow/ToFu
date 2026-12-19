//! `venue_submission_policy` tool helper plus the optional submission-policy
//! block shared by `paper_audit` and `paper_review`.
//!
//! Every rule comes from [`tofu_research::research::submission_policy`]; this
//! module only maps tool arguments onto the pure evaluator and renders its
//! report. Missing policy data or unverified rules stay explicit `unknown`
//! findings — never 0 or a clean pass.

#![forbid(unsafe_code)]

use std::path::Path;

use serde_json::{json, Value};
use tofu_research::research::submission_policy::{
    bundled_policy_file, evaluate_submission, AuthorIdentity, HistoryEntry, PolicyEvaluationReport,
    PolicyFile,
};

use super::fs_ops::resolve_confined_path;

/// Evaluate a submission-policy request. Returns `Ok(None)` when the caller did
/// not opt into policy evaluation (legacy `paper_audit`/`paper_review` calls
/// pass neither `venue` nor `authors` and keep their old output unchanged).
pub(crate) fn evaluate_optional(
    workspace: &Path,
    args: &Value,
    trigger_on_venue: bool,
) -> Result<Option<Value>, String> {
    let has_authors = args.get("authors").is_some();
    let has_ledger = args.get("ledger").is_some();
    let has_venue = args
        .get("venue")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let requested = args
        .get("submission_policy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !(has_authors || has_ledger || requested || (trigger_on_venue && has_venue)) {
        return Ok(None);
    }
    evaluate(workspace, args).map(Some)
}

/// Evaluate and render the full report (used by `venue_submission_policy`).
pub(crate) fn run_tool(workspace: &Path, args: &Value) -> Result<String, String> {
    evaluate(workspace, args).map(|value| value.to_string())
}

fn evaluate(workspace: &Path, args: &Value) -> Result<Value, String> {
    let venue = args
        .get("venue")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if venue.is_empty() {
        return Err("venue is required (venue id or display name)".to_owned());
    }
    let authors = parse_authors(args)?;
    let ledger = parse_ledger(args)?;
    let policy = load_policy(workspace, args)?;
    let report = evaluate_submission(policy.as_ref(), venue, &authors, &ledger);
    Ok(render_report(&report, policy.as_ref()))
}

fn render_report(report: &PolicyEvaluationReport, policy: Option<&PolicyFile>) -> Value {
    json!({
        "venue": report.venue,
        "status": report.status(),
        "unknown": report.has_unknown(),
        "limit_exceeded": report.has_limit_exceeded(),
        "policy_document_status": policy.map(|file| file.document_status),
        "findings": report.findings,
        "counts": report.counts,
    })
}

fn parse_authors(args: &Value) -> Result<Vec<AuthorIdentity>, String> {
    let Some(items) = args.get("authors").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(name) => Ok(AuthorIdentity {
                author_id: name.trim().to_owned(),
                orcid: None,
                openreview_email: None,
            }),
            Value::Object(_) => serde_json::from_value::<AuthorIdentity>(item.clone())
                .map_err(|e| format!("invalid author entry: {e}")),
            other => Err(format!(
                "author entry must be a string or object, got {other}"
            )),
        })
        .collect()
}

fn parse_ledger(args: &Value) -> Result<Vec<HistoryEntry>, String> {
    let Some(items) = args.get("ledger").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .map(|item| {
            serde_json::from_value::<HistoryEntry>(item.clone())
                .map_err(|e| format!("invalid ledger entry: {e}"))
        })
        .collect()
}

fn load_policy(workspace: &Path, args: &Value) -> Result<Option<PolicyFile>, String> {
    if let Some(inline) = args.get("policy").filter(|v| v.is_object()) {
        return serde_json::from_value::<PolicyFile>(inline.clone())
            .map(Some)
            .map_err(|e| format!("invalid inline policy: {e}"));
    }
    if let Some(raw_path) = args
        .get("policy_file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let path = resolve_confined_path(workspace, raw_path)?;
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read policy_file {raw_path}: {e}"))?;
        return serde_json::from_str::<PolicyFile>(&text)
            .map(Some)
            .map_err(|e| format!("invalid policy_file {raw_path}: {e}"));
    }
    bundled_policy_file()
        .map(Some)
        .map_err(|e| format!("bundled venue submission policy is unreadable: {e}"))
}
