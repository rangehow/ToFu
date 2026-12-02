//! Pure-Rust checkout landing parsers, lane parsers, impact selection helpers,
//! content shadow helpers, and modifications history ordering
//! (`checkout_landing.py`, `lanes.py`, `impact_selection.py`, `content_shadow.py`, `modifications.py`).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use crate::error::{ProjectError, ProjectResult};

// ═══════════════════════════════════════════════════════
//  Checkout Landing (`checkout_landing.py`)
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
//  Lanes (`lanes.py`)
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

// ═══════════════════════════════════════════════════════
//  Impact Selection (`impact_selection.py`)
// ═══════════════════════════════════════════════════════

const MODULE_UNIT: &str = "<module>";

pub fn imp_unit_of(qualname: &str) -> String {
    let base = qualname
        .split_once(".<locals>")
        .map(|(b, _)| b)
        .unwrap_or(qualname);
    if base.is_empty() || base.split('.').any(|p| p.starts_with('<')) {
        MODULE_UNIT.to_owned()
    } else {
        base.to_owned()
    }
}

pub fn imp_digest(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    hex::encode(h.finalize())[..20].to_owned()
}

pub fn imp_parse_ls_tree(stdout: &str) -> Map<String, Value> {
    let mut blobs = Map::new();
    for entry in stdout.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() >= 3 && parts[1] == "blob" {
            blobs.insert(path.to_owned(), Value::String(parts[2].to_owned()));
        }
    }
    blobs
}

pub fn imp_tree_listings(paths: &[String], wanted_dirs: &[String]) -> Map<String, Value> {
    let mut children: HashMap<String, BTreeSet<&str>> = HashMap::new();
    children.entry(String::new()).or_default();
    for path in paths {
        let parts: Vec<&str> = path.split('/').collect();
        for depth in 0..parts.len() {
            let dir = if depth == 0 {
                String::new()
            } else {
                parts[..depth].join("/")
            };
            children.entry(dir).or_default().insert(parts[depth]);
        }
    }
    let mut out = Map::new();
    if wanted_dirs.is_empty() {
        for (dir, names) in children {
            let joined: Vec<&str> = names.into_iter().collect();
            out.insert(dir, Value::String(imp_digest(&joined.join("\0"))));
        }
    } else {
        for dir in wanted_dirs {
            let joined: Vec<&str> = children
                .get(dir)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default();
            out.insert(dir.clone(), Value::String(imp_digest(&joined.join("\0"))));
        }
    }
    out
}

pub fn imp_conftest_chain(test: &str, known_paths: Option<&HashSet<String>>) -> Vec<String> {
    let mut chain = Vec::new();
    let mut dir = match test.rfind('/') {
        Some(pos) => &test[..pos],
        None => "",
    };
    loop {
        let candidate = if dir.is_empty() {
            "conftest.py".to_owned()
        } else {
            format!("{dir}/conftest.py")
        };
        if known_paths.map(|s| s.contains(&candidate)).unwrap_or(true) {
            chain.push(candidate);
        }
        if dir.is_empty() {
            chain.reverse();
            return chain;
        }
        dir = match dir.rfind('/') {
            Some(pos) => &dir[..pos],
            None => "",
        };
    }
}

// ═══════════════════════════════════════════════════════
//  Content Shadow (`content_shadow.py`)
// ═══════════════════════════════════════════════════════

pub fn cs_relative(root: &str, path: &str) -> ProjectResult<String> {
    let prefix = format!("{}/", root.trim_end_matches('/'));
    let Some(relative) = path.strip_prefix(&prefix) else {
        return Err(ProjectError::Value("candidate outside source root".into()));
    };
    if relative.is_empty() || relative.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(ProjectError::Value("non-canonical candidate path".into()));
    }
    Ok(relative.to_owned())
}

pub fn cs_entry_bytes(size: i64, relative: &str, allocated: i64) -> i64 {
    let rounded = ((size + 4095) / 4096) * 4096;
    allocated.max(rounded) + (relative.len() as i64) * 6 + 512
}

pub fn cs_validate_manifest(data: &Value, expected_format: &str) -> bool {
    let Some(obj) = data.as_object() else {
        return false;
    };
    if obj.get("format").and_then(Value::as_str) != Some(expected_format) {
        return false;
    }
    let Some(entries) = obj.get("entries").and_then(Value::as_object) else {
        return false;
    };
    entries.values().all(|v| {
        let Some(eo) = v.as_object() else {
            return false;
        };
        let sb_ok = eo
            .get("storageBytes")
            .and_then(|x| if x.is_boolean() { None } else { x.as_i64() })
            .is_some_and(|n| n >= 0);
        let id_ok = eo
            .get("identity")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.len() == 6
                    && arr.iter().all(|item| {
                        item.as_i64()
                            .filter(|_| !item.is_boolean())
                            .is_some_and(|n| n >= 0)
                    })
            });
        sb_ok && id_ok
    })
}

pub fn cs_rewrite_bytes(raw_b64: &str, replacements: &[(String, String)]) -> ProjectResult<String> {
    let raw = BASE64
        .decode(raw_b64.as_bytes())
        .map_err(|e| ProjectError::Value(format!("invalid base64: {e}")))?;
    if replacements.is_empty() {
        return Ok(raw_b64.to_owned());
    }
    let map: HashMap<&[u8], &[u8]> = replacements
        .iter()
        .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
        .collect();
    let mut out = Vec::with_capacity(raw.len());
    let mut start = 0usize;
    while start < raw.len() {
        let end = match raw[start..].iter().position(|&b| b == b'\n') {
            Some(pos) => start + pos + 1,
            None => raw.len(),
        };
        let line = &raw[start..end];
        start = end;
        if let Some(nul) = line.iter().position(|&b| b == 0) {
            let path = &line[..nul];
            let tail = &line[nul..];
            out.extend_from_slice(map.get(path).copied().unwrap_or(path));
            out.extend_from_slice(tail);
        } else if let Some(colon) = line.iter().rposition(|&b| b == b':') {
            let path = &line[..colon];
            let tail = &line[colon..];
            out.extend_from_slice(map.get(path).copied().unwrap_or(path));
            out.extend_from_slice(tail);
        } else {
            out.extend_from_slice(line);
        }
    }
    Ok(BASE64.encode(&out))
}

pub fn cs_rewrite_withheld(withheld: &Value, replacements: &HashMap<String, String>) -> Value {
    let Some(obj) = withheld.as_object() else {
        return withheld.clone();
    };
    if replacements.is_empty() {
        return withheld.clone();
    }
    let mut files: Vec<(String, i64, Value, Value)> = obj
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let a = row.as_array()?;
                    let orig = a.first()?.as_str()?;
                    let mapped = replacements
                        .get(orig)
                        .cloned()
                        .unwrap_or_else(|| orig.to_owned());
                    let count = a.get(1)?.as_i64()?;
                    Some((
                        mapped,
                        count,
                        a.get(2).cloned().unwrap_or(json!(0)),
                        a.get(3).cloned().unwrap_or(json!(0)),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = obj.clone();
    out.insert(
        "files".into(),
        Value::Array(
            files
                .into_iter()
                .map(|(p, c, lo, hi)| json!([p, c, lo, hi]))
                .collect(),
        ),
    );
    Value::Object(out)
}

// ═══════════════════════════════════════════════════════
//  Modifications (`modifications.py`)
// ═══════════════════════════════════════════════════════

pub fn mod_default_live_action(mod_type: &str, existed: bool) -> String {
    match mod_type {
        "write_file" => {
            if existed {
                "written".into()
            } else {
                "created".into()
            }
        }
        "apply_diff" | "apply_diffs" => "patched".into(),
        "insert_content" | "insert_contents" => "inserted".into(),
        "run_command" => {
            if existed {
                "modified".into()
            } else {
                "created".into()
            }
        }
        other => other.to_owned(),
    }
}

pub fn mod_ordered_rows(mut rows: Vec<Value>) -> Vec<Value> {
    rows.sort_by(|a, b| {
        let ka = a.get("journalKey").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("journalKey").and_then(Value::as_str).unwrap_or("");
        ka.cmp(kb)
    });
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(cid) = row.get("changeId").and_then(Value::as_str) {
            if !cid.is_empty() && !seen.insert(cid.to_owned()) {
                continue;
            }
        }
        result.push(row);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_and_impact_helpers() {
        assert_eq!(imp_unit_of("Foo.bar.<locals>.inner"), "Foo.bar");
        assert_eq!(imp_unit_of("<module>"), "<module>");
        assert_eq!(
            imp_conftest_chain("tests/a/b/test_x.py", None),
            vec![
                "conftest.py",
                "tests/conftest.py",
                "tests/a/conftest.py",
                "tests/a/b/conftest.py"
            ]
        );
        assert_eq!(lanes_branch_slug("feat/my branch!!"), "feat-my-branch");
        assert_eq!(mod_default_live_action("apply_diff", true), "patched");
    }
}
