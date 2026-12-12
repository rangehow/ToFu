//! Cross-run idea portfolio: mechanism fingerprints, duplicate detection and
//! retirement. Pure logic over accepted-idea artifacts and portfolio rows;
//! persistence stays in the owner-scoped `research.ideas.v1` record namespace
//! driven by the resident ideate executor.
//!
//! Deduplication is equality over a normalized mechanism token set (title
//! excluded, stopwords removed, naive plural stripping). No similarity
//! threshold is introduced: paraphrases with disjoint vocabulary can escape
//! the fingerprint, which is an acknowledged recall limit rather than a
//! tuned cutoff.

use crate::json_util::{canonical_digest, truncate_chars};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

pub const PORTFOLIO_NAMESPACE: &str = "research.ideas.v1";

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "and", "or", "of", "to", "in", "on", "for", "with", "by", "is", "are", "be",
    "this", "that", "these", "those", "from", "into", "via", "as", "at", "it", "its", "we", "our",
];

fn mechanism_tokens(idea: &Value) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for field in ["core_mechanism", "new_invariant", "failure_cause"] {
        let Some(text) = idea.get(field).and_then(Value::as_str) else {
            continue;
        };
        for raw in text.split(|c: char| !c.is_alphanumeric()) {
            let lowered = raw.to_lowercase();
            if lowered.chars().count() < 4 || STOPWORDS.contains(&lowered.as_str()) {
                continue;
            }
            // Naive singularization folds trivial plural paraphrases.
            let token = lowered
                .strip_suffix("ies")
                .map(|stem| format!("{stem}y"))
                .or_else(|| lowered.strip_suffix('s').map(str::to_owned))
                .unwrap_or(lowered);
            if token.chars().count() >= 4 {
                tokens.insert(token);
            }
        }
    }
    tokens
}

/// Deterministic mechanism fingerprint for one idea artifact. Ideas without
/// any mechanism vocabulary return `None` and are never deduplicated.
pub fn idea_fingerprint(idea: &Value) -> Option<String> {
    let tokens = mechanism_tokens(idea);
    if tokens.is_empty() {
        return None;
    }
    let joined = tokens.into_iter().collect::<Vec<_>>().join(" ");
    Some(canonical_digest(&json!({"mechanism_tokens": joined})))
}

pub fn portfolio_key(owner: u64, fingerprint: &str) -> String {
    format!("{owner}:{fingerprint}")
}

/// The portfolio record written for an accepted idea.
pub fn portfolio_row(owner: u64, task: &str, idea: &Value, now_ms: u64) -> Option<Value> {
    let fingerprint = idea_fingerprint(idea)?;
    Some(json!({
        "fingerprint":fingerprint,
        "title":truncate_chars(idea.get("title").and_then(Value::as_str).unwrap_or(""), 200),
        "kind":idea.get("kind").and_then(Value::as_str).unwrap_or(""),
        "linked_gap_id":idea.get("linked_gap_id").and_then(Value::as_str).unwrap_or(""),
        "direction":truncate_chars(idea.get("direction").and_then(Value::as_str).unwrap_or(""), 500),
        "task_id":task,
        "owner_user_id":owner,
        "status":"accepted",
        "updated_at_ms":now_ms,
    }))
}

/// Split prepared survivors into novel candidates and portfolio duplicates.
/// Duplicates keep their raw index and gain `reject_stage: "portfolio"` so
/// they merge into the ideate rejected audit exactly like structural rejects.
pub fn partition_portfolio_duplicates(
    survivors: &[Value],
    known_fingerprints: &HashSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    let mut novel = Vec::new();
    let mut duplicates = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in survivors {
        let idea = entry.get("idea").cloned().unwrap_or(Value::Null);
        let fingerprint = idea_fingerprint(&idea);
        let duplicate = fingerprint
            .as_ref()
            .is_some_and(|fp| known_fingerprints.contains(fp) || !seen.insert(fp.clone()));
        if duplicate {
            let mut record = idea;
            if let Some(object) = record.as_object_mut() {
                object.insert(
                    "reject_stage".to_string(),
                    Value::String("portfolio".to_string()),
                );
                object.insert(
                    "reject_reason".to_string(),
                    Value::String(format!(
                        "mechanism fingerprint {} already accepted in the cross-run portfolio",
                        fingerprint.unwrap_or_default()
                    )),
                );
            }
            duplicates.push(json!({
                "raw_index":entry.get("raw_index").cloned().unwrap_or(Value::Null),
                "record":record
            }));
        } else {
            novel.push(entry.clone());
        }
    }
    (novel, duplicates)
}

/// Retire portfolio rows whose linked gap was explicitly closed by revised
/// survey evidence (the same closure signal `revision_retire_closed_gaps`
/// applies to candidates). Returns updated rows; unchanged rows are cloned.
pub fn retire_closed_gaps(
    rows: &[Value],
    closed_gap_ids: &HashSet<String>,
    now_ms: u64,
) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let linked = row["linked_gap_id"].as_str().unwrap_or("");
            if !linked.is_empty() && closed_gap_ids.contains(linked) && row["status"] == "accepted"
            {
                let mut updated = row.clone();
                updated["status"] = json!("retired");
                updated["updated_at_ms"] = json!(now_ms);
                updated
            } else {
                row.clone()
            }
        })
        .collect()
}

/// Fingerprints currently active (accepted) in a portfolio row set.
pub fn active_fingerprints(rows: &[Value]) -> HashSet<String> {
    rows.iter()
        .filter(|row| row["status"].as_str() == Some("accepted"))
        .filter_map(|row| row["fingerprint"].as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idea(title: &str, mechanism: &str, invariant: &str) -> Value {
        json!({
            "title":title,"kind":"methodology","linked_gap_id":"gap-1",
            "core_mechanism":mechanism,"new_invariant":invariant,
            "failure_cause":"collapse under distribution shift"
        })
    }

    #[test]
    fn fingerprint_ignores_title_and_trivial_plurals() {
        let a = idea(
            "One title",
            "adaptive cache eviction policy",
            "bounded memory reuse",
        );
        let b = idea(
            "Completely different title",
            "adaptive caches eviction policies",
            "bounded memory reuse",
        );
        assert_eq!(idea_fingerprint(&a), idea_fingerprint(&b));
        let c = idea(
            "Third",
            "quantum error correction lattices",
            "topological protection",
        );
        assert_ne!(idea_fingerprint(&a), idea_fingerprint(&c));
    }

    #[test]
    fn duplicates_partition_and_retirement() {
        let known: HashSet<String> =
            [idea_fingerprint(&idea("x", "adaptive cache eviction", "bounded reuse")).unwrap()]
                .into_iter()
                .collect();
        let survivors = vec![
            json!({"raw_index":0,"idea":idea("dup","adaptive cache eviction","bounded reuse")}),
            json!({"raw_index":1,"idea":idea("new","sparse attention routing","token budget sparsity")}),
            json!({"raw_index":2,"idea":idea("new again","sparse attention routing","token budget sparsity")}),
        ];
        let (novel, duplicates) = partition_portfolio_duplicates(&survivors, &known);
        assert_eq!(novel.len(), 1);
        assert_eq!(duplicates.len(), 2);
        assert_eq!(duplicates[0]["record"]["reject_stage"], "portfolio");
        assert_eq!(duplicates[1]["raw_index"], 2);

        let rows = vec![json!({
            "fingerprint":"fp1","linked_gap_id":"gap-1","status":"accepted"
        })];
        let closed: HashSet<String> = ["gap-1".to_string()].into_iter().collect();
        let updated = retire_closed_gaps(&rows, &closed, 42);
        assert_eq!(updated[0]["status"], "retired");
        assert!(active_fingerprints(&updated).is_empty());
        assert_eq!(active_fingerprints(&rows).len(), 1);
    }

    #[test]
    fn empty_mechanism_has_no_fingerprint() {
        assert!(idea_fingerprint(&json!({"title":"t","core_mechanism":"the and of"})).is_none());
    }
}
