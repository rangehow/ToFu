//! Pure-Rust checkout landing and lane Git output parsers (`checkout_landing`, `lanes`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

// ═══════════════════════════════════════════════════════
//  Checkout Landing (`checkout_landing`)
// ═══════════════════════════════════════════════════════

pub fn cl_parse_changes(stdout: &str) -> Vec<Value> {
    let tokens: Vec<&str> = stdout.split('\0').collect();
    let mut changes = Vec::new();
    let mut i = 0usize;
    while i + 1 < tokens.len() {
        let meta = tokens[i].trim_start_matches(':');
        let path = tokens[i + 1];
        i += 2;
        let parts: Vec<&str> = meta.split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let (old_mode, new_mode, old_oid, new_oid) = (parts[0], parts[1], parts[2], parts[3]);
        let old = if old_mode == "000000" {
            Value::Null
        } else {
            json!({"mode": old_mode, "oid": old_oid})
        };
        let new = if new_mode == "000000" {
            Value::Null
        } else {
            json!({"mode": new_mode, "oid": new_oid})
        };
        changes.push(json!([path, old, new]));
    }
    changes
}

pub fn cl_check_staged(listed: &str, steps: &[Value]) -> Vec<String> {
    let mut index: HashMap<&str, Vec<&str>> = HashMap::new();
    for record in listed.split('\0') {
        if let Some((meta, path)) = record.split_once('\t') {
            if !path.is_empty() {
                index.insert(path, meta.split(' ').collect());
            }
        }
    }
    let mut staged = Vec::new();
    for step in steps {
        let Some(path) = step.get("path").and_then(Value::as_str) else {
            continue;
        };
        let actual: Option<(&str, &str)> = match index.get(path) {
            None => None,
            Some(parts) => {
                if parts.len() < 4 || parts[0] != "H" || parts[3] != "0" {
                    staged.push(path.to_owned());
                    continue;
                }
                Some((parts[1], parts[2]))
            }
        };
        let matches_entry = |entry: Option<&Value>| -> bool {
            match (actual, entry.filter(|v| !v.is_null())) {
                (None, None) => true,
                (Some((am, ao)), Some(e)) => {
                    e.get("mode").and_then(Value::as_str) == Some(am)
                        && e.get("oid").and_then(Value::as_str) == Some(ao)
                }
                _ => false,
            }
        };
        if !matches_entry(step.get("old")) && !matches_entry(step.get("new")) {
            staged.push(path.to_owned());
        }
    }
    staged
}

// ═══════════════════════════════════════════════════════
//  Lanes (`lanes`)
// ═══════════════════════════════════════════════════════

pub fn lanes_is_checkpoint_body(body: &str, trailer: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.contains(trailer) {
        return true;
    }
    let subject = trimmed.lines().next().unwrap_or("");
    subject.starts_with("Lane submission:") || subject.starts_with("Lane checkpoint:")
}

pub fn lanes_parse_reflog_trees(stdout: &str) -> Map<String, Value> {
    let mut trees = Map::new();
    for line in stdout.lines() {
        if let Some((commit, tree)) = line.split_once(' ') {
            if !commit.is_empty() && !tree.is_empty() && !trees.contains_key(tree) {
                trees.insert(tree.to_owned(), Value::String(commit.to_owned()));
            }
        }
    }
    trees
}

pub fn lanes_parse_checkouts(stdout: &str) -> Vec<Value> {
    let mut found = Vec::new();
    let mut path: Option<String> = None;
    let mut head = String::new();
    let mut branch = String::new();
    for line in stdout.lines().chain(std::iter::once("")) {
        if let Some(rest) = line.strip_prefix("worktree ") {
            path = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("HEAD ") {
            head = rest.to_owned();
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            branch = rest.to_owned();
        } else if line.is_empty() {
            if let Some(p) = path.take() {
                found.push(json!({"path": p, "head": head, "branch": branch}));
                head = String::new();
                branch = String::new();
            }
        }
    }
    found
}

fn lane_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("lane slug"))
}

pub fn lanes_branch_slug(branch: &str) -> String {
    let replaced = lane_slug_re().replace_all(branch, "-");
    let trimmed = replaced.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        "lane".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_and_lane_parsers() {
        assert_eq!(lanes_branch_slug("feat/my branch!!"), "feat-my-branch");
        assert!(lanes_is_checkpoint_body(
            "Lane checkpoint: work\n",
            "Tofu-Lane-Checkpoint:"
        ));
    }
}
