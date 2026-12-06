//! Documentation path integrity.
//!
//! `tofu-xtask docs-paths` reports backticked repository paths in tracked
//! Markdown that do not resolve to a tracked file or directory. The Python
//! retirement left thousands of such references; the checked-in baseline keeps
//! a burn-down ratchet without blocking work on legacy documents.
//!
//! `--check` fails when a document grows past its baseline, when a new document
//! introduces a stale path, or when `docs/catalog.json` names a missing
//! contract, guard or generator. Shrinking a legacy document is reported so the
//! baseline can be tightened, but does not fail the gate.
//!
//! The scanner reads `git ls-files`, never the working tree, so ignored Python
//! residue under `lib/` cannot make a retired path look current.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};

use serde_json::{json, Value};

pub const BASELINE: &str = "docs/stale_paths_baseline.json";
pub const FORMAT: &str = "tofu.stale-paths/v1";
const CATALOG: &str = "docs/catalog.json";

const ROOTS: &[&str] = &[
    ".github/",
    "android/",
    "benchmarks/",
    "bootstrap_pkg/",
    "clients/",
    "contracts/",
    "debug/",
    "deploy/",
    "designs/",
    "docs/",
    "evaluations/",
    "frontend/",
    "ios/",
    "lib/",
    "packages/",
    "plugins/",
    "routes/",
    "scripts/",
    "serverctl_pkg/",
    "static/",
    "tests/",
    "tofu_agent/",
    "tofu_db/",
    "tofu_workers/",
];

const SKIP_CHARS: &[char] = &[
    '<', '>', '*', '{', '}', '|', '$', '(', ')', '…', '"', '\'', '[', ']',
];

pub fn run(root: &Path, check: bool, write_baseline: bool) -> Result<ExitCode, String> {
    if check && write_baseline {
        return Err("docs-paths takes either --check or --write-baseline".into());
    }
    let tracked = tracked_files(root)?;
    let stale = stale_paths(root, &tracked)?;
    let catalog_errors = catalog_errors(root, &tracked)?;

    if write_baseline {
        let baseline: BTreeMap<&str, usize> = stale
            .iter()
            .map(|(doc, paths)| (doc.as_str(), paths.len()))
            .collect();
        let document = json!({ "format": FORMAT, "baseline": baseline });
        let text = serde_json::to_string_pretty(&document)
            .map_err(|error| format!("{BASELINE}: {error}"))?
            + "\n";
        fs::write(root.join(BASELINE), text).map_err(|error| format!("{BASELINE}: {error}"))?;
        println!("wrote {BASELINE} for {} documents", stale.len());
        return Ok(ExitCode::SUCCESS);
    }

    if !check {
        print_report(&stale, &catalog_errors);
        return Ok(if catalog_errors.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let baseline = read_baseline(root)?;
    let mut errors = Vec::new();
    let mut tighten = Vec::new();
    for (doc, paths) in &stale {
        match baseline.get(doc) {
            None => errors.push(format!(
                "{doc}: {} stale path(s), not in the baseline; first: {}",
                paths.len(),
                paths.iter().next().map(String::as_str).unwrap_or("")
            )),
            Some(limit) if paths.len() > *limit => errors.push(format!(
                "{doc}: stale paths grew {} -> {}; first: {}",
                limit,
                paths.len(),
                paths.iter().next().map(String::as_str).unwrap_or("")
            )),
            Some(limit) if paths.len() < *limit => {
                tighten.push(format!("{doc}: {} -> {}", limit, paths.len()))
            }
            _ => {}
        }
    }
    for doc in baseline.keys() {
        if !tracked.contains(doc) {
            tighten.push(format!("{doc}: baseline entry is no longer tracked"));
        }
    }
    errors.extend(catalog_errors);

    if errors.is_empty() {
        println!(
            "docs paths fresh: {} working-tree Markdown files, {} legacy documents in baseline",
            tracked.iter().filter(|path| path.ends_with(".md")).count(),
            baseline.len()
        );
        for notice in tighten {
            println!("tighten {BASELINE}: {notice}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    for error in &errors {
        eprintln!("{error}");
    }
    eprintln!("run: make docs-paths -- dry-run report; make docs-paths-baseline to tighten");
    Ok(ExitCode::FAILURE)
}

// Tracked plus non-ignored untracked files. Ignored Python-era residue under
// `lib/` must not make a retired path look current, while a new Rust source file
// referenced by a doc before its first commit is a real working path.
fn tracked_files(root: &Path) -> Result<BTreeSet<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .map_err(|error| format!("git ls-files: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(ToString::to_string)
        .collect())
}

fn stale_paths(
    root: &Path,
    tracked: &BTreeSet<String>,
) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let docs: Vec<&String> = tracked
        .iter()
        .filter(|path| path.starts_with("docs/") && path.ends_with(".md"))
        .collect();
    let mut stale = BTreeMap::new();
    for doc in docs {
        let text = fs::read_to_string(root.join(doc)).map_err(|error| format!("{doc}: {error}"))?;
        let missing: BTreeSet<String> = extract_paths(&text)
            .into_iter()
            .filter(|path| !exists(tracked, path))
            .collect();
        if !missing.is_empty() {
            stale.insert(doc.clone(), missing);
        }
    }
    Ok(stale)
}

fn extract_paths(text: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find(|ch| ch == '`' || ch == '\n') else {
            break;
        };
        if after.as_bytes()[end] == b'\n' {
            rest = &after[end + 1..];
            continue;
        }
        let token = &after[..end];
        for part in token.split(|ch: char| ch.is_whitespace() || ch == ',') {
            if let Some(path) = clean_path(part) {
                paths.insert(path);
            }
        }
        rest = &after[end + 1..];
    }
    paths
}

fn clean_path(token: &str) -> Option<String> {
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
        )
    });
    if token.is_empty() || token.contains(SKIP_CHARS) || token.contains("://") {
        return None;
    }
    let token = token
        .split("::")
        .next()
        .unwrap_or(token)
        .split('#')
        .next()
        .unwrap_or(token);
    let token = strip_line_suffix(token);
    if !ROOTS.iter().any(|root| token.starts_with(root)) {
        return None;
    }
    Some(token.trim_end_matches(['.', ';', ':']).to_string())
}

fn strip_line_suffix(token: &str) -> &str {
    let mut result = token;
    if let Some(index) = token.rfind(':') {
        if token[index + 1..].chars().all(|ch| ch.is_ascii_digit()) && index + 1 < token.len() {
            result = &token[..index];
        }
    }
    result
}

fn exists(tracked: &BTreeSet<String>, path: &str) -> bool {
    if tracked.contains(path) {
        return true;
    }
    let prefix = format!("{}/", path.trim_end_matches('/'));
    tracked.iter().any(|file| file.starts_with(&prefix))
}

fn read_baseline(root: &Path) -> Result<BTreeMap<String, usize>, String> {
    let path = root.join(BASELINE);
    if !path.is_file() {
        return Err(format!(
            "{BASELINE} is missing; run: make docs-paths-baseline"
        ));
    }
    let text = fs::read_to_string(&path).map_err(|error| format!("{BASELINE}: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{BASELINE}: invalid JSON: {error}"))?;
    if document.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(format!("{BASELINE}: format must be {FORMAT}"));
    }
    let baseline = document
        .get("baseline")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{BASELINE}: missing baseline object"))?;
    let mut result = BTreeMap::new();
    for (doc, count) in baseline {
        let count = count
            .as_u64()
            .ok_or_else(|| format!("{BASELINE}: {doc} count is not an integer"))?
            as usize;
        result.insert(doc.clone(), count);
    }
    Ok(result)
}

fn catalog_errors(root: &Path, tracked: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let text =
        fs::read_to_string(root.join(CATALOG)).map_err(|error| format!("{CATALOG}: {error}"))?;
    let catalog: Value =
        serde_json::from_str(&text).map_err(|error| format!("{CATALOG}: invalid JSON: {error}"))?;
    let mut errors = Vec::new();
    let mut check = |section: &str, key: &str, path: &str| {
        if let Some(path) = clean_catalog_path(path) {
            if !exists(tracked, &path) {
                errors.push(format!("{CATALOG}: {section}.{key} names missing {path}"));
            }
        }
    };
    for section in [
        "authority",
        "domain_maps",
        "developer_guides",
        "operator_guides",
        "compliance",
    ] {
        if let Some(entries) = catalog.get(section).and_then(Value::as_array) {
            for entry in entries {
                if let Some(path) = entry.as_str() {
                    check(section, "path", path);
                }
            }
        }
    }
    for section in ["contracts", "generated"] {
        if let Some(entries) = catalog.get(section).and_then(Value::as_array) {
            for entry in entries {
                if let Some(object) = entry.as_object() {
                    for key in ["path", "guard", "generator"] {
                        if let Some(path) = object.get(key).and_then(Value::as_str) {
                            check(section, key, path);
                        }
                    }
                }
            }
        }
    }
    Ok(errors)
}

fn clean_catalog_path(path: &str) -> Option<String> {
    let path = path
        .split("::")
        .next()
        .unwrap_or(path)
        .split('#')
        .next()
        .unwrap_or(path);
    if path.contains(' ') || path.contains('*') || path.contains('{') || path.contains('<') {
        return None;
    }
    if path.contains("://") {
        return None;
    }
    if !path.contains('/') && !path.ends_with(".md") && !path.ends_with(".json") {
        return None;
    }
    Some(path.trim_end_matches(['.', ',', ';']).to_string())
}

fn print_report(stale: &BTreeMap<String, BTreeSet<String>>, catalog: &[String]) {
    let total: usize = stale.values().map(BTreeSet::len).sum();
    println!(
        "{} documents contain {total} stale repository paths",
        stale.len()
    );
    let mut rows: Vec<(&String, &BTreeSet<String>)> = stale.iter().collect();
    rows.sort_by_key(|(_, paths)| std::cmp::Reverse(paths.len()));
    for (doc, paths) in rows.iter().take(20) {
        println!("{:5} {}", paths.len(), doc);
    }
    if !catalog.is_empty() {
        println!("{} catalog path error(s)", catalog.len());
        for error in catalog.iter().take(20) {
            println!("  {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_backticked_repository_paths() {
        let text = "`lib/old.py`, `packages/a/src/lib.rs:42`, `make test`, \
                    `docs/a.md#section`, `https://example.test/x`, `contracts/a.json`";
        let paths = extract_paths(text);
        assert!(paths.contains("lib/old.py"));
        assert!(paths.contains("packages/a/src/lib.rs"));
        assert!(paths.contains("docs/a.md"));
        assert!(paths.contains("contracts/a.json"));
        assert!(!paths.iter().any(|path| path.contains("make")));
        assert!(!paths.iter().any(|path| path.contains("example.test")));
    }

    #[test]
    fn a_file_or_any_file_below_a_directory_counts_as_tracked() {
        let tracked: BTreeSet<String> = [
            "packages/a/src/lib.rs".to_string(),
            "docs/README.md".to_string(),
        ]
        .into_iter()
        .collect();
        assert!(exists(&tracked, "packages/a/src/lib.rs"));
        assert!(exists(&tracked, "packages/a/src"));
        assert!(exists(&tracked, "docs/"));
        assert!(!exists(&tracked, "lib/old.py"));
    }

    #[test]
    fn fenced_code_blocks_are_not_scanned() {
        let text = "```bash\npytest -q tests/old.py\n```\n`tests/current`";
        let paths = extract_paths(text);
        assert!(!paths.contains("tests/old.py"));
        assert!(paths.contains("tests/current"));
    }

    #[test]
    fn catalog_paths_strip_line_and_test_suffixes() {
        assert_eq!(
            clean_catalog_path("tests/a.py::test_one").as_deref(),
            Some("tests/a.py")
        );
        assert_eq!(
            clean_catalog_path("docs/a.md#section").as_deref(),
            Some("docs/a.md")
        );
        assert_eq!(clean_catalog_path("make contracts"), None);
        assert_eq!(clean_catalog_path("packages/a/src/{a,b}.rs"), None);
    }
}
