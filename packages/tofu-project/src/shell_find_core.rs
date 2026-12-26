//! Bounded GNU-order directory walk for the `run_command` `find` fast path
//! (`packages/tofu-project/src`).

use serde_json::{json, Value};
use std::fs::{self, ReadDir};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::shlex_compat;

fn render_path(root_display: &str, parts: &[String]) -> String {
    if parts.is_empty() {
        return root_display.to_owned();
    }
    let trimmed = root_display.trim_end_matches('/');
    format!("{trimmed}/{}", parts.join("/"))
}

pub fn shell_find(
    base: &str,
    root: &str,
    patterns: &[String],
    case_sensitive: bool,
    entry_type: &str,
    max_depth: Option<usize>,
    min_depth: usize,
    limit: Option<usize>,
    scan_budget: usize,
    deadline_s: u64,
) -> Option<Value> {
    let root_abs = if root.starts_with('/') {
        root.to_owned()
    } else {
        shlex_compat::posix_join(base, root)
    };
    if !Path::new(&root_abs).is_dir() {
        return None;
    }
    let comparable: Vec<String> = if case_sensitive {
        patterns.to_vec()
    } else {
        patterns.iter().map(|p| p.to_lowercase()).collect()
    };
    let name_matches = |name: &str| -> bool {
        let probe = if case_sensitive {
            name.to_owned()
        } else {
            name.to_lowercase()
        };
        comparable
            .iter()
            .any(|pat| shlex_compat::fnmatchcase(&probe, pat))
    };
    let type_matches = |is_dir: bool, is_file: bool| -> bool {
        match entry_type {
            "f" => is_file,
            "d" => is_dir,
            _ => true,
        }
    };

    let deadline = Instant::now() + Duration::from_secs(deadline_s);
    let mut budget = scan_budget;
    let mut entries: Vec<String> = Vec::new();
    let mut exhausted = false;

    if min_depth == 0 {
        let trimmed = root.trim_end_matches('/');
        let base_name = trimmed
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(root);
        if name_matches(base_name) && type_matches(true, false) {
            if limit.map(|l| entries.len() >= l).unwrap_or(false) {
                return Some(
                    json!({"entries": entries, "complete": true, "exhausted": false, "truncated": false}),
                );
            }
            entries.push(render_path(root, &[]));
        }
    }
    if max_depth == Some(0) {
        return Some(
            json!({"entries": entries, "complete": true, "exhausted": false, "truncated": false}),
        );
    }

    let Ok(root_iter) = fs::read_dir(&root_abs) else {
        return Some(
            json!({"entries": entries, "complete": false, "exhausted": true, "truncated": true}),
        );
    };
    let mut stack: Vec<(ReadDir, Vec<String>, usize)> = vec![(root_iter, Vec::new(), 0)];
    let depth_cap = max_depth.unwrap_or(1 << 30);

    while let Some(frame) = stack.last_mut() {
        if budget == 0 || Instant::now() >= deadline {
            exhausted = true;
            break;
        }
        let next_item = frame.0.next();
        let Some(entry_res) = next_item else {
            stack.pop();
            continue;
        };
        let Ok(entry) = entry_res else {
            stack.pop();
            continue;
        };
        budget = budget.saturating_sub(1);
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        let mut child_parts = frame.1.clone();
        child_parts.push(name.clone());
        let entry_depth = frame.2 + 1;

        if entry_depth >= min_depth && name_matches(&name) && type_matches(is_dir, is_file) {
            if limit.map(|l| entries.len() >= l).unwrap_or(false) {
                return Some(
                    json!({"entries": entries, "complete": true, "exhausted": false, "truncated": false}),
                );
            }
            entries.push(render_path(root, &child_parts));
        }
        if is_dir && entry_depth < depth_cap {
            if let Ok(sub_iter) = fs::read_dir(entry.path()) {
                stack.push((sub_iter, child_parts, entry_depth));
            }
        }
    }

    Some(json!({
        "entries": entries,
        "complete": !exhausted,
        "exhausted": exhausted,
        "truncated": exhausted,
    }))
}
