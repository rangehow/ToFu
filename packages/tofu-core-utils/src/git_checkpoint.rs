//! Pure-Rust Git checkpoint path classification and integration output parsers.
//!
//! Shared by the execution engine (`tofu-core-rs`) and the project integration
//! dashboard (`tofu-front-host`) for checkpoint safety checks, task slugging,
//! and parsing `git diff --numstat`, `git status --porcelain -z`, and
//! `git worktree list --porcelain` outputs.

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::OnceLock;

const FORBIDDEN_CHECKPOINT_PARTS: &[&str] = &[
    ".git",
    ".mypy_cache",
    ".playwright-cli",
    ".project_sessions",
    ".pytest_cache",
    ".ruff_cache",
    ".tofu_trash",
    "__pycache__",
    "node_modules",
];

const FORBIDDEN_CHECKPOINT_ROOTS: &[&str] = &[
    ".eval-runs",
    "abtest_workdir",
    "data",
    "eval-runs",
    "evaluation_results",
    "logs",
    "output",
    "swebench_workdir",
    "uploads",
];

const PROJECT_GATE_REQUIRED_SUFFIXES: &[&str] = &[
    ".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".rs", ".go", ".java", ".kt", ".swift",
    ".rb", ".php", ".ini", ".cfg", ".env", ".cjs", ".css", ".html", ".js", ".json", ".jsx", ".mjs",
    ".py", ".sh", ".sql", ".toml", ".ts", ".tsx", ".yaml", ".yml",
];

fn normalize_checkpoint_path(path: &str) -> String {
    let mut normalized = path.replace('\\', "/").trim_matches('/').to_owned();
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_owned();
    }
    normalized
}

/// Return up to 64 paths that must never be admitted into a workspace checkpoint.
pub fn gcp_forbidden_checkpoint_paths(paths: &[String], publication_bound: bool) -> Vec<String> {
    let mut refused = Vec::new();
    for raw in paths {
        let normalized = normalize_checkpoint_path(raw);
        let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
        let has_forbidden_part = parts.iter().any(|part| {
            let low = part.to_lowercase();
            FORBIDDEN_CHECKPOINT_PARTS.contains(&low.as_str())
                || low.starts_with(".tofu")
                || (publication_bound && (low == ".env" || low.starts_with(".env.")))
        });
        if normalized.is_empty()
            || parts
                .first()
                .is_some_and(|first| FORBIDDEN_CHECKPOINT_ROOTS.contains(first))
            || has_forbidden_part
            || normalized.ends_with(".pyc")
            || normalized.ends_with(".pyo")
            || normalized.starts_with("data/integration/worktrees/")
        {
            refused.push(raw.clone());
            if refused.len() >= 64 {
                break;
            }
        }
    }
    refused
}

/// Return paths whose change requires running the project semantic verification gate.
pub fn gcp_semantic_gate_paths(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let norm = normalize_checkpoint_path(raw);
        let p = Path::new(&norm);
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let suffix = match name.rfind('.') {
            Some(idx) if idx > 0 => format!(".{}", &name[idx + 1..]),
            _ => String::new(),
        };
        if PROJECT_GATE_REQUIRED_SUFFIXES.contains(&suffix.as_str())
            || matches!(name.as_str(), "dockerfile" | "makefile" | "gnumakefile")
            || name.starts_with(".env")
        {
            out.push(raw.clone());
        }
    }
    out
}

fn ic_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("valid static regex: ic_slug_re"))
}

/// Produce a filesystem- and branch-safe deterministic slug for an integration task ID.
pub fn ic_safe_task(task_id: &str) -> String {
    let replaced = ic_slug_re().replace_all(task_id, "-");
    let trimmed = replaced.trim_matches(|c| c == '.' || c == '-');
    let slug: String = trimmed.chars().take(48).collect();
    let slug = if slug.is_empty() { "task" } else { &slug };
    let digest = hex::encode(Sha256::digest(task_id.as_bytes()));
    format!("{slug}-{}", &digest[..10])
}

/// Parse `git diff --numstat` output into a bounded file list and aggregate counts.
pub fn ic_parse_numstat(stdout: &str, cap: usize) -> Value {
    let mut files = Vec::new();
    let mut adds: i64 = 0;
    let mut dels: i64 = 0;
    let mut total: i64 = 0;
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        total += 1;
        let a = if parts[0] == "-" {
            0
        } else {
            parts[0].parse::<i64>().unwrap_or(0)
        };
        let d = if parts[1] == "-" {
            0
        } else {
            parts[1].parse::<i64>().unwrap_or(0)
        };
        adds += a;
        dels += d;
        if files.len() < cap {
            files.push(json!({"path": parts[parts.len() - 1], "adds": a, "dels": d}));
        }
    }
    json!({"files": files, "totalFiles": total, "adds": adds, "dels": dels})
}

/// Parse `git status --porcelain -z` output into modified/deleted/untracked counters.
pub fn ic_parse_porcelain_z(stdout: &str) -> Value {
    let entries: Vec<&str> = stdout.split('\0').filter(|p| !p.is_empty()).collect();
    let mut modified: i64 = 0;
    let mut deleted: i64 = 0;
    let mut untracked: i64 = 0;
    let mut idx = 0;
    while idx < entries.len() {
        let entry = entries[idx];
        let code: String = entry.chars().take(2).collect();
        if code == "??" {
            untracked += 1;
        } else if code.contains('D') {
            deleted += 1;
        } else {
            modified += 1;
        }
        idx += if code.contains('R') || code.contains('C') {
            2
        } else {
            1
        };
    }
    json!({
        "modified": modified,
        "deleted": deleted,
        "untracked": untracked,
        "total": modified + deleted + untracked,
        "timedOut": false,
        "scanned": true,
    })
}

/// Parse `git worktree list --porcelain` (NUL- or newline-delimited) into inventory rows.
pub fn ic_parse_worktree_inventory(stdout: &str) -> Vec<Value> {
    let (block_separator, field_separator) = if stdout.contains('\0') {
        ("\0\0", '\0')
    } else {
        ("\n\n", '\n')
    };
    let mut inventory = Vec::new();
    for block in stdout.split(block_separator) {
        if block.trim().is_empty() {
            continue;
        }
        let mut item = Map::new();
        item.insert("path".into(), Value::String(String::new()));
        item.insert("head".into(), Value::String(String::new()));
        item.insert("branch".into(), Value::String(String::new()));
        item.insert("detached".into(), Value::Bool(false));
        item.insert("prunable".into(), Value::Bool(false));
        for line in block.split(field_separator) {
            let (key, value) = match line.split_once(' ') {
                Some((k, v)) => (k, v),
                None => (line, ""),
            };
            match key {
                "worktree" => {
                    item.insert("path".into(), Value::String(value.to_owned()));
                }
                "HEAD" => {
                    item.insert("head".into(), Value::String(value.to_owned()));
                }
                "branch" => {
                    let b = value.strip_prefix("refs/heads/").unwrap_or(value);
                    item.insert("branch".into(), Value::String(b.to_owned()));
                }
                "detached" => {
                    item.insert("detached".into(), Value::Bool(true));
                }
                "prunable" => {
                    item.insert("prunable".into(), Value::Bool(true));
                    item.insert("prunableReason".into(), Value::String(value.to_owned()));
                }
                _ => {}
            }
        }
        inventory.push(Value::Object(item));
    }
    inventory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_and_semantic_gate_paths() {
        assert_eq!(normalize_checkpoint_path("./a\\b/"), "a/b");
        assert_eq!(
            gcp_forbidden_checkpoint_paths(
                &[
                    ".env".into(),
                    "src/app.rs".into(),
                    ".tofu/foo".into(),
                    "data/integration/worktrees/x".into(),
                ],
                true,
            ),
            vec![".env", ".tofu/foo", "data/integration/worktrees/x"]
        );
        assert_eq!(
            gcp_forbidden_checkpoint_paths(&[".env".into(), "node_modules/x.js".into()], false),
            vec!["node_modules/x.js"]
        );
        assert_eq!(
            gcp_semantic_gate_paths(&["README.md".into(), "Makefile".into(), "a.rs".into()]),
            vec!["Makefile", "a.rs"]
        );
    }

    #[test]
    fn safe_task_slug_is_deterministic_and_bounded() {
        let slug = ic_safe_task("task/with spaces:123");
        assert!(slug.starts_with("task-with-spaces-123-"));
        assert_eq!(slug, ic_safe_task("task/with spaces:123"));
        let empty = ic_safe_task("...");
        assert!(empty.starts_with("task-"));
    }

    #[test]
    fn parse_numstat_porcelain_and_worktrees() {
        let stat = ic_parse_numstat("10\t2\tsrc/a.rs\n-\t-\timg.png\n", 10);
        assert_eq!(stat["totalFiles"], 2);
        assert_eq!(stat["adds"], 10);
        assert_eq!(stat["dels"], 2);

        let porc = ic_parse_porcelain_z(" M a.rs\0R  new.rs\0old.rs\0?? u.txt\0 D del.rs\0");
        assert_eq!(porc["modified"], 2);
        assert_eq!(porc["deleted"], 1);
        assert_eq!(porc["untracked"], 1);
        assert_eq!(porc["total"], 4);

        let inv = ic_parse_worktree_inventory(
            "worktree /repo\nHEAD abc123\nbranch refs/heads/main\n\n\
             worktree /repo/.wt\nHEAD def456\ndetached\nprunable gitdir file points to non-existent location\n",
        );
        assert_eq!(inv.len(), 2);
        assert_eq!(inv[0]["branch"], "main");
        assert_eq!(inv[1]["detached"], true);
        assert_eq!(inv[1]["prunable"], true);
    }
}
