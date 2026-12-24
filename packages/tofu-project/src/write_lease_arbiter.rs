#![forbid(unsafe_code)]
//! Write-path arbitration for DAG task nodes.
//!
//! Responsibility: decide, purely from declared read/write scope sets, whether
//! a candidate node may write into the shared checkout or must run in its own
//! isolated task worktree. Two dependency-free tasks whose write scopes
//! overlap never serialize behind a lock; they fan out into separate
//! worktrees.
//!
//! Entry points: [`normalize_scope_prefix`], [`scopes_overlap`],
//! [`scope_sets_intersect`], [`decide_write_isolation`].
//!
//! Invariants: project-relative prefixes only (no absolute paths, no `..`, no
//! mid-path wildcards); an empty prefix means the repo root and always
//! isolates; decisions are deterministic and clock-free.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "isolation", rename_all = "snake_case")]
pub enum WriteIsolationMode {
    ReadOnly,
    SharedCheckoutDisjoint,
    IsolatedTaskWorktree { lane_branch: String },
}

pub fn normalize_scope_prefix(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().replace('\\', "/");
    if s.contains('\0') {
        return Err("Scope path cannot contain null byte".into());
    }
    if s.starts_with('/') || (s.len() >= 2 && s.as_bytes()[1] == b':') {
        return Err(format!(
            "Scope path must be project-relative, got absolute path '{raw}'"
        ));
    }
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_owned();
    }
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    loop {
        if let Some(stripped) = s.strip_suffix("/**") {
            s = stripped.to_owned();
        } else if let Some(stripped) = s.strip_suffix("/*") {
            s = stripped.to_owned();
        } else if s.ends_with('/') {
            s.pop();
        } else {
            break;
        }
    }
    if s == "." || s == "*" || s == "**" {
        return Ok(String::new());
    }
    if s.split('/')
        .any(|seg| seg == ".." || seg.contains('*') || seg.contains('?'))
    {
        return Err(format!(
            "Invalid traversal or mid-path wildcard in scope '{raw}'; use directory or file prefix"
        ));
    }
    Ok(s)
}

pub fn scopes_overlap(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    if a == b {
        return true;
    }
    if let Some(rest) = b.strip_prefix(a) {
        if rest.starts_with('/') {
            return true;
        }
    }
    if let Some(rest) = a.strip_prefix(b) {
        if rest.starts_with('/') {
            return true;
        }
    }
    false
}

pub fn scope_sets_intersect(set_a: &[String], set_b: &[String]) -> bool {
    set_a
        .iter()
        .any(|a| set_b.iter().any(|b| scopes_overlap(a, b)))
}

pub fn decide_write_isolation(
    dag_revision: u64,
    candidate_node_id: &str,
    candidate_write_scopes: &[String],
    active_writers: &[(String, Vec<String>)],
) -> WriteIsolationMode {
    isolation_for(
        dag_revision,
        candidate_node_id,
        candidate_write_scopes,
        |path| {
            active_writers
                .iter()
                .any(|(_, scopes)| scopes.iter().any(|s| scopes_overlap(path, s)))
        },
    )
}

/// Borrow normalized paths for one pump pass. Each new admission is visible
/// immediately to the rest of the wave, including isolated writers.
#[derive(Default)]
pub(crate) struct ActiveWriteScopes<'a>(BTreeSet<&'a str>);

impl<'a> ActiveWriteScopes<'a> {
    pub(crate) fn extend(&mut self, scopes: &'a [String]) {
        self.0.extend(scopes.iter().map(String::as_str));
    }

    fn overlaps(&self, path: &str) -> bool {
        if self.0.contains("")
            || self.0.contains(path)
            || path
                .match_indices('/')
                .any(|(i, _)| self.0.contains(&path[..i]))
        {
            return true;
        }
        // Start at the slash: "src.txt" sorts between "src" and "src/file".
        let prefix = format!("{path}/");
        self.0
            .range(prefix.as_str()..)
            .next()
            .is_some_and(|s| s.starts_with(&prefix))
    }

    pub(crate) fn admit(
        &mut self,
        revision: u64,
        id: &str,
        scopes: &'a [String],
    ) -> WriteIsolationMode {
        let isolation = isolation_for(revision, id, scopes, |path| self.overlaps(path));
        self.extend(scopes);
        isolation
    }
}

fn isolation_for(
    dag_revision: u64,
    candidate_node_id: &str,
    scopes: &[String],
    overlaps: impl Fn(&str) -> bool,
) -> WriteIsolationMode {
    if scopes.is_empty() {
        return WriteIsolationMode::ReadOnly;
    }

    if !scopes.iter().any(|path| path.is_empty() || overlaps(path)) {
        WriteIsolationMode::SharedCheckoutDisjoint
    } else {
        WriteIsolationMode::IsolatedTaskWorktree {
            lane_branch: dag_lane_branch(dag_revision, candidate_node_id),
        }
    }
}

/// Shared by allocation and verified retirement of an isolated node.
pub fn dag_lane_branch(dag_revision: u64, candidate_node_id: &str) -> String {
    let sanitized: String = candidate_node_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("tofu-dag-r{dag_revision}-{sanitized}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_normalization_is_project_relative_and_rejects_escapes() {
        assert_eq!(
            normalize_scope_prefix("./frontend//src/").unwrap(),
            "frontend/src"
        );
        assert_eq!(normalize_scope_prefix("src/**").unwrap(), "src");
        assert_eq!(normalize_scope_prefix("*").unwrap(), "");
        assert_eq!(normalize_scope_prefix(".").unwrap(), "");
        assert!(normalize_scope_prefix("/etc/passwd")
            .unwrap_err()
            .contains("must be project-relative"));
        assert!(normalize_scope_prefix("../outside")
            .unwrap_err()
            .contains("Invalid traversal"));
        assert!(normalize_scope_prefix("src/*/x")
            .unwrap_err()
            .contains("mid-path wildcard"));
        assert!(normalize_scope_prefix("C:\\Windows")
            .unwrap_err()
            .contains("must be project-relative"));
    }

    #[test]
    fn sibling_paths_do_not_overlap_but_nested_paths_do() {
        assert!(!scopes_overlap("frontend/src/auth", "frontend/src/theme"));
        assert!(scopes_overlap(
            "frontend/src",
            "frontend/src/studio/cards.ts"
        ));
        assert!(scopes_overlap("", "anything"));
        assert!(scopes_overlap("a/b", "a/b"));
        assert!(!scopes_overlap("a/bc", "a/b"));
    }

    #[test]
    fn root_and_overlapping_writers_are_isolated_while_disjoint_readers_stay_shared() {
        let active = vec![("n1".to_owned(), vec!["frontend/src/studio".to_owned()])];
        assert_eq!(
            decide_write_isolation(3, "n2", &[], &active),
            WriteIsolationMode::ReadOnly
        );
        assert_eq!(
            decide_write_isolation(3, "n2", &["backend/src".to_owned()], &active),
            WriteIsolationMode::SharedCheckoutDisjoint
        );
        assert_eq!(
            decide_write_isolation(
                3,
                "n2",
                &["frontend/src/studio/cards.ts".to_owned()],
                &active
            ),
            WriteIsolationMode::IsolatedTaskWorktree {
                lane_branch: "tofu-dag-r3-n2".to_owned()
            }
        );
        assert!(matches!(
            decide_write_isolation(3, "n3", &[String::new()], &[]),
            WriteIsolationMode::IsolatedTaskWorktree { .. }
        ));
        // Non-alphanumeric node ids cannot inject path syntax into a branch name.
        assert_eq!(
            decide_write_isolation(
                1,
                "weird/../id",
                &["frontend/src/studio/x.ts".to_owned()],
                &active
            ),
            WriteIsolationMode::IsolatedTaskWorktree {
                lane_branch: "tofu-dag-r1-weird----id".to_owned()
            }
        );
    }
}
