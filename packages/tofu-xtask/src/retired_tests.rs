//! Retirement ledger for the deleted Python test tree.
//!
//! `docs/evidence/rust-migration-status-20261204/retired-test-coverage.json`
//! assigns every Python test file deleted at the zero-Python boundary to one
//! owner row. Each row either names retained Rust/JavaScript suites that
//! exercise the behavior, or records an explicit retirement/gap reason.
//!
//! `tofu-xtask retired-tests --check --git` recomputes the owner inventory
//! from the boundary commit's parent, so a stale or incomplete ledger fails
//! instead of silently losing coverage.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub const LEDGER: &str = "docs/evidence/rust-migration-status-20261204/retired-test-coverage.json";
pub const CONTRACT: &str = "tofu.retired-test-coverage/v1";

const DECISIONS: &[&str] = &["replaced", "retired", "gap"];

struct Row {
    owner: String,
    files: u64,
    functions: u64,
    decision: String,
    suites: Vec<String>,
    note: String,
}

pub fn verify(root: &Path, git: bool) -> Result<String, String> {
    let text =
        fs::read_to_string(root.join(LEDGER)).map_err(|error| format!("{LEDGER}: {error}"))?;
    let ledger: Value =
        serde_json::from_str(&text).map_err(|error| format!("{LEDGER}: invalid JSON: {error}"))?;
    let mut errors = Vec::new();

    if ledger.get("contract").and_then(Value::as_str) != Some(CONTRACT) {
        errors.push(format!("{LEDGER}: contract must be {CONTRACT:?}"));
    }

    let boundary = ledger
        .get("boundary")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{LEDGER}: missing boundary object"))?;
    let commit = boundary
        .get("commit")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{LEDGER}: missing boundary.commit"))?;
    let parent = boundary
        .get("parent")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{LEDGER}: missing boundary.parent"))?;
    let boundary_files = boundary
        .get("files")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{LEDGER}: missing boundary.files"))?;
    let boundary_functions = boundary
        .get("functions")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{LEDGER}: missing boundary.functions"))?;

    let rows = parse_rows(&ledger, &mut errors);
    let mut seen = BTreeSet::new();
    for row in &rows {
        if !seen.insert(row.owner.clone()) {
            errors.push(format!("{}: duplicate owner row", row.owner));
        }
        if !DECISIONS.contains(&row.decision.as_str()) {
            errors.push(format!(
                "{}: unknown decision {:?}",
                row.owner, row.decision
            ));
        }
        if row.note.trim().is_empty() {
            errors.push(format!("{}: missing decision note", row.owner));
        }
        match row.decision.as_str() {
            "replaced" => {
                if row.suites.is_empty() {
                    errors.push(format!("{}: replaced row names no suites", row.owner));
                }
                for suite in &row.suites {
                    if !has_retained_test(root, suite) {
                        errors.push(format!(
                            "{}: suite {suite:?} is missing or contains no retained tests",
                            row.owner
                        ));
                    }
                }
            }
            "retired" | "gap" => {
                if !row.suites.is_empty() {
                    errors.push(format!(
                        "{}: {} row must not name suites",
                        row.owner, row.decision
                    ));
                }
            }
            _ => {}
        }
    }

    let files: u64 = rows.iter().map(|row| row.files).sum();
    let functions: u64 = rows.iter().map(|row| row.functions).sum();
    if files != boundary_files {
        errors.push(format!(
            "boundary.files is {boundary_files}, owner rows total {files}"
        ));
    }
    if functions != boundary_functions {
        errors.push(format!(
            "boundary.functions is {boundary_functions}, owner rows total {functions}"
        ));
    }

    let replaced = rows.iter().filter(|row| row.decision == "replaced").count();
    let retired = rows.iter().filter(|row| row.decision == "retired").count();
    let gap = rows.iter().filter(|row| row.decision == "gap").count();
    let summary = ledger
        .get("summary")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{LEDGER}: missing summary object"))?;
    for (key, expected) in [
        ("owners", rows.len() as u64),
        ("replaced", replaced as u64),
        ("retired", retired as u64),
        ("gap", gap as u64),
        ("filesReplaced", sum_files(&rows, "replaced")),
        ("filesRetired", sum_files(&rows, "retired")),
        ("filesGap", sum_files(&rows, "gap")),
    ] {
        if summary.get(key).and_then(Value::as_u64) != Some(expected) {
            errors.push(format!("summary.{key} must be {expected}"));
        }
    }

    if git {
        verify_git_boundary(root, commit, parent, &rows, &mut errors);
    }

    if errors.is_empty() {
        let replaced_files = sum_files(&rows, "replaced");
        Ok(format!(
            "retired-test coverage fresh: {} owners, {} files ({} replaced, {} retired, {} gap)",
            rows.len(),
            files,
            replaced_files,
            sum_files(&rows, "retired"),
            sum_files(&rows, "gap"),
        ))
    } else {
        Err(errors.join("\n"))
    }
}

fn sum_files(rows: &[Row], decision: &str) -> u64 {
    rows.iter()
        .filter(|row| row.decision == decision)
        .map(|row| row.files)
        .sum()
}

fn parse_rows(ledger: &Value, errors: &mut Vec<String>) -> Vec<Row> {
    let Some(owners) = ledger.get("owners").and_then(Value::as_array) else {
        errors.push(format!("{LEDGER}: missing owners array"));
        return Vec::new();
    };
    let mut rows = Vec::with_capacity(owners.len());
    for (index, item) in owners.iter().enumerate() {
        let owner = item.get("owner").and_then(Value::as_str).unwrap_or("");
        if owner.is_empty() {
            errors.push(format!("owners[{index}]: missing owner"));
            continue;
        }
        let Some(files) = item.get("files").and_then(Value::as_u64) else {
            errors.push(format!("{owner}: missing files"));
            continue;
        };
        if files == 0 {
            errors.push(format!("{owner}: files must be positive"));
        }
        let Some(functions) = item.get("functions").and_then(Value::as_u64) else {
            errors.push(format!("{owner}: missing functions"));
            continue;
        };
        let decision = item
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let suites = item
            .get("suites")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let note = item
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        rows.push(Row {
            owner: owner.to_string(),
            files,
            functions,
            decision,
            suites,
            note,
        });
    }
    rows
}

fn verify_git_boundary(
    root: &Path,
    commit: &str,
    expected_parent: &str,
    rows: &[Row],
    errors: &mut Vec<String>,
) {
    let parent = match git(root, &["rev-parse", &format!("{commit}^")]) {
        Ok(parent) => parent.trim().to_string(),
        Err(error) => {
            errors.push(format!("cannot resolve {commit}^: {error}"));
            return;
        }
    };
    if parent != expected_parent {
        errors.push(format!(
            "boundary.parent is {expected_parent}, Git resolves {parent}"
        ));
    }

    let tree = match git(root, &["ls-tree", "-r", "--name-only", &parent]) {
        Ok(tree) => tree,
        Err(error) => {
            errors.push(format!("cannot list {parent}: {error}"));
            return;
        }
    };
    let mut actual: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for path in tree.lines().filter(|path| is_test_file(path)) {
        actual.entry(owner_of(path)).or_default().0 += 1;
    }

    match git(
        root,
        &[
            "grep",
            "-o",
            "-E",
            r"\bdef[[:space:]]+test",
            &parent,
            "--",
            "*.py",
        ],
    ) {
        Ok(matches) => {
            for line in matches.lines() {
                let mut parts = line.splitn(3, ':');
                let _commit = parts.next();
                let Some(path) = parts.next() else {
                    continue;
                };
                if parts.next().is_some() && is_test_file(path) {
                    actual.entry(owner_of(path)).or_default().1 += 1;
                }
            }
        }
        Err(error) => errors.push(format!(
            "cannot count test definitions at {parent}: {error}"
        )),
    }

    let ledger: BTreeMap<&str, &Row> = rows.iter().map(|row| (row.owner.as_str(), row)).collect();
    for (owner, (files, functions)) in &actual {
        match ledger.get(owner.as_str()) {
            Some(row) => {
                if row.files != *files {
                    errors.push(format!(
                        "{owner}: ledger says {} files, Git boundary has {files}",
                        row.files
                    ));
                }
                if row.functions != *functions {
                    errors.push(format!(
                        "{owner}: ledger says {} functions, Git boundary has {functions}",
                        row.functions
                    ));
                }
            }
            None => errors.push(format!("{owner}: deleted owner missing from ledger")),
        }
    }
    for owner in ledger.keys() {
        if !actual.contains_key(*owner) {
            errors.push(format!("{owner}: ledger owner is not in the Git boundary"));
        }
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    // `git grep` exits 1 when nothing matches; that is a valid empty result.
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    String::from_utf8(output.stdout).map_err(|error| format!("git output: {error}"))
}

/// The deleted-test owner partition: `tests/<owner>/...`, `packages/<pkg>/...`,
/// `plugins/<plugin>/...`, a special `android/runtime`, else the first segment.
fn owner_of(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("tests/") {
        if let Some((directory, _)) = rest.split_once('/') {
            return format!("tests/{directory}");
        }
        return "tests".to_string();
    }
    if path.starts_with("packages/") || path.starts_with("plugins/") {
        return path.split('/').take(2).collect::<Vec<_>>().join("/");
    }
    if path.starts_with("android/runtime/") {
        return "android/runtime".to_string();
    }
    path.split('/').next().unwrap_or(path).to_string()
}

/// The deleted file pattern: any `.py` under a `test`/`tests` segment, or a
/// basename starting `test_` / ending `_test.py`.
fn is_test_file(path: &str) -> bool {
    if !path.ends_with(".py") {
        return false;
    }
    let mut segments = path.split('/').peekable();
    let mut base = "";
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            base = segment;
        } else if segment == "test" || segment == "tests" {
            return true;
        }
    }
    base.starts_with("test_") || base.ends_with("_test.py")
}

fn has_retained_test(root: &Path, suite: &str) -> bool {
    let path = root.join(suite);
    if path.is_file() {
        return file_has_test(&path);
    }
    if !path.is_dir() {
        return false;
    }
    let mut stack = vec![path];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if !matches!(
                    name.as_ref(),
                    "target" | "node_modules" | ".git" | "vendor" | "dist"
                ) {
                    stack.push(path);
                }
            } else if file_has_test(&path) {
                return true;
            }
        }
    }
    false
}

fn file_has_test(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if !matches!(extension, "rs" | "js" | "cjs" | "mjs" | "ts") {
        return false;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    match extension {
        "rs" => text.contains("#[test]") || text.contains("#[tokio::test]"),
        _ => has_call(&text, "test(") || has_call(&text, "it(") || has_call(&text, "describe("),
    }
}

fn has_call(text: &str, needle: &str) -> bool {
    let mut offset = 0;
    while let Some(found) = text[offset..].find(needle) {
        let at = offset + found;
        let before = text[..at].chars().next_back();
        if !before.is_some_and(|value| value.is_alphanumeric() || value == '_') {
            return true;
        }
        offset = at + needle.len();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{is_test_file, owner_of};

    #[test]
    fn owner_partition_matches_the_deleted_tree() {
        assert_eq!(owner_of("tests/paper/test_build.py"), "tests/paper");
        assert_eq!(owner_of("tests/_seed.py"), "tests");
        assert_eq!(
            owner_of("packages/tofu-search/tests/test_x.py"),
            "packages/tofu-search"
        );
        assert_eq!(
            owner_of("plugins/tofu-trading/test_x.py"),
            "plugins/tofu-trading"
        );
        assert_eq!(
            owner_of("android/runtime/tests/test_x.py"),
            "android/runtime"
        );
        assert_eq!(owner_of("scripts/test_x.py"), "scripts");
    }

    #[test]
    fn test_file_pattern_matches_the_retirement_glob() {
        assert!(is_test_file("tests/paper/test_build.py"));
        assert!(is_test_file("tests/paper/_helper.py"));
        assert!(is_test_file("packages/x/test_y.py"));
        assert!(is_test_file("packages/x/y_test.py"));
        assert!(is_test_file("tests/fixtures/data.json.py"));
        assert!(!is_test_file("packages/x/src/y.py"));
        assert!(!is_test_file("tests/fixtures/data.json"));
    }
}
