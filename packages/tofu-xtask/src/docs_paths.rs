//! Documentation path, fence, and catalog integrity.
//!
//! `tofu-xtask docs-paths` verifies three structural invariants across all
//! `docs/**/*.md` files and all tracked `AGENTS.md` files (root + nested):
//!
//! 1. Backticked repository paths outside fenced code blocks resolve to an
//!    existing tracked file or directory (at repo root, or relative to the
//!    document's own directory for nested `AGENTS.md` guides).
//! 2. Every scanned Markdown file has balanced triple-backtick code fences.
//! 3. `docs/catalog.json` contains no missing paths and no duplicate entries.
//!
//! `--check` fails on any stale path above `docs/stale_paths_baseline.json`,
//! any unbalanced code fence, or any missing/duplicate catalog entry.
//!
//! The scanner reads `git ls-files --cached --others --exclude-standard`
//! filtered to existing working-tree paths, so gitignored residue under `lib/`
//! cannot make a retired path look current while unstaged edits/deletions are
//! reflected accurately.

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
    let scanned = scanned_markdown_files(&tracked);
    let MarkdownScan {
        stale,
        fence_errors,
    } = scan_markdown(root, &tracked, &scanned)?;
    let catalog_errors = catalog_errors(root, &tracked)?;
    let retired_python = retired_python_errors(root, &tracked)?;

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
        print_report(&stale, &fence_errors, &catalog_errors, &retired_python);
        return Ok(
            if fence_errors.is_empty() && catalog_errors.is_empty() && retired_python.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            },
        );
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
    errors.extend(fence_errors);
    errors.extend(catalog_errors);
    errors.extend(retired_python);

    if errors.is_empty() {
        println!(
            "docs paths fresh: {} scanned Markdown files, 0 unbalanced fences, 0 catalog errors, 0 retired Python references, {} legacy documents in baseline",
            scanned.len(),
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

// Tracked plus non-ignored untracked files that currently exist in the working
// tree. Ignored Python-era residue under `lib/` must not make a retired path
// look current, while a new Rust source file (or an unstaged deletion) in the
// working tree is observed accurately before commit.
pub(crate) fn tracked_files(root: &Path) -> Result<BTreeSet<String>, String> {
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
        .filter(|path| !path.is_empty() && root.join(path).exists())
        .map(ToString::to_string)
        .collect())
}

fn is_scanned_markdown(path: &str) -> bool {
    (path.starts_with("docs/") && path.ends_with(".md"))
        || (path.starts_with(".agents/") && path.ends_with(".md"))
        || path == "AGENTS.md"
        || path.ends_with("/AGENTS.md")
        || matches!(path, "README.md" | "README_CN.md" | "CONTRIBUTING.md")
}

fn scanned_markdown_files(tracked: &BTreeSet<String>) -> Vec<String> {
    tracked
        .iter()
        .filter(|path| is_scanned_markdown(path))
        .cloned()
        .collect()
}

struct MarkdownScan {
    stale: BTreeMap<String, BTreeSet<String>>,
    fence_errors: Vec<String>,
}

fn scan_markdown(
    root: &Path,
    tracked: &BTreeSet<String>,
    docs: &[String],
) -> Result<MarkdownScan, String> {
    let mut stale = BTreeMap::new();
    let mut fence_errors = Vec::new();
    for doc in docs {
        let text = fs::read_to_string(root.join(doc)).map_err(|error| format!("{doc}: {error}"))?;
        if let Some(open_line) = unbalanced_code_fence(&text) {
            fence_errors.push(format!(
                "{doc}: unbalanced code fence (unclosed block opened at line {open_line})"
            ));
        }
        let missing: BTreeSet<String> = extract_paths(&text)
            .into_iter()
            .filter(|path| !exists_for_doc(tracked, doc, path))
            .collect();
        if !missing.is_empty() {
            stale.insert(doc.clone(), missing);
        }
    }
    Ok(MarkdownScan {
        stale,
        fence_errors,
    })
}

fn fence_prefix(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if !trimmed.starts_with("```") {
        return None;
    }
    let ticks = trimmed.bytes().take_while(|byte| *byte == b'`').count();
    let rest = trimmed[ticks..].trim();
    Some((ticks, rest))
}

/// Returns the 1-based line number of an unclosed fenced code block, if any.
fn unbalanced_code_fence(text: &str) -> Option<usize> {
    let mut open_fence: Option<(usize, usize)> = None;
    for (index, line) in text.lines().enumerate() {
        let Some((ticks, rest)) = fence_prefix(line) else {
            continue;
        };
        match open_fence {
            None => open_fence = Some((index + 1, ticks)),
            Some((_, open_ticks)) => {
                if ticks >= open_ticks && rest.is_empty() {
                    open_fence = None;
                }
            }
        }
    }
    open_fence.map(|(line_no, _)| line_no)
}

fn extract_paths(text: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    let mut open_ticks: Option<usize> = None;
    for line in text.lines() {
        if let Some((ticks, rest)) = fence_prefix(line) {
            match open_ticks {
                None => open_ticks = Some(ticks),
                Some(open) if ticks >= open && rest.is_empty() => open_ticks = None,
                Some(_) => {}
            }
            continue;
        }
        if open_ticks.is_some() {
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else {
                break;
            };
            let token = &after[..end];
            for part in token.split(|ch: char| ch.is_whitespace() || ch == ',') {
                if let Some(path) = clean_path(part) {
                    paths.insert(path);
                }
            }
            rest = &after[end + 1..];
        }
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

/// Known gitignored build-output trees under tracked `ROOTS` that documentation
/// legitimately names (`AGENTS.md`: "`static/vite` is gitignored build output,
/// so a checkout can be complete and still have no servable UI").
const GITIGNORED_BUILD_OUTPUTS: &[&str] = &["static/vite"];

fn exists(tracked: &BTreeSet<String>, path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    if GITIGNORED_BUILD_OUTPUTS
        .iter()
        .any(|dir| trimmed == *dir || trimmed.starts_with(&format!("{dir}/")))
    {
        return true;
    }
    if tracked.contains(path) {
        return true;
    }
    let prefix = format!("{trimmed}/");
    tracked.iter().any(|file| file.starts_with(&prefix))
}

fn exists_for_doc(tracked: &BTreeSet<String>, doc: &str, path: &str) -> bool {
    if exists(tracked, path) {
        return true;
    }
    if let Some((dir, _)) = doc.rsplit_once('/') {
        let relative = format!("{dir}/{path}");
        if exists(tracked, &relative) {
            return true;
        }
    }
    false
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
    catalog_errors_from_str(&text, tracked)
}

fn catalog_errors_from_str(text: &str, tracked: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let catalog: Value =
        serde_json::from_str(text).map_err(|error| format!("{CATALOG}: invalid JSON: {error}"))?;
    let mut errors = Vec::new();
    let mut seen_entries: BTreeMap<String, String> = BTreeMap::new();

    fn check_path(
        tracked: &BTreeSet<String>,
        errors: &mut Vec<String>,
        section: &str,
        key: &str,
        path: &str,
    ) {
        if let Some(cleaned) = clean_catalog_path(path) {
            if !exists(tracked, &cleaned) {
                errors.push(format!(
                    "{CATALOG}: {section}.{key} names missing {cleaned}"
                ));
            }
        }
    }
    fn record_entry(
        seen_entries: &mut BTreeMap<String, String>,
        errors: &mut Vec<String>,
        section: &str,
        path: &str,
    ) {
        if let Some(previous) = seen_entries.get(path) {
            errors.push(format!(
                "{CATALOG}: duplicate entry {path} in {section} (already listed in {previous})"
            ));
        } else {
            seen_entries.insert(path.to_string(), section.to_string());
        }
    }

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
                    record_entry(&mut seen_entries, &mut errors, section, path);
                    check_path(tracked, &mut errors, section, "path", path);
                }
            }
        }
    }
    for section in ["contracts", "generated"] {
        if let Some(entries) = catalog.get(section).and_then(Value::as_array) {
            for entry in entries {
                if let Some(object) = entry.as_object() {
                    if let Some(path) = object.get("path").and_then(Value::as_str) {
                        record_entry(&mut seen_entries, &mut errors, section, path);
                    }
                    if let Some(doc) = object.get("doc").and_then(Value::as_str) {
                        seen_entries
                            .entry(doc.to_string())
                            .or_insert_with(|| format!("{section}.doc"));
                    }
                    for key in ["path", "guard", "generator", "doc"] {
                        if let Some(path) = object.get(key).and_then(Value::as_str) {
                            check_path(tracked, &mut errors, section, key, path);
                        }
                    }
                }
            }
        }
    }

    // Bidirectional completeness: every tracked active doc (`docs/**/*.md` outside
    // `docs/evidence/`) and every non-fixture contract under `contracts/` must be
    // registered in `docs/catalog.json` so LLM discovery never misses new authorities.
    for path in tracked {
        let needs_catalog = (path.starts_with("docs/")
            && path.ends_with(".md")
            && !path.starts_with("docs/evidence/")
            && path != "docs/AGENTS.md")
            || (path.starts_with("contracts/")
                && (path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml"))
                && !path.starts_with("contracts/fixtures/")
                && !(path.starts_with("contracts/api_v1_paths/") && path.ends_with(".yaml")));
        if needs_catalog && !seen_entries.contains_key(path) {
            errors.push(format!(
                "{CATALOG}: missing catalog entry for tracked authority/contract {path}"
            ));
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

const RETIRED_PYTHON_COMMANDS: &[&str] = &[
    "python3 serverctl.py",
    "python serverctl.py",
    "python3 server.py",
    "python server.py",
    "python3 local_kernel.py",
    "python local_kernel.py",
    "python3 scripts/storage_deep_clean.py",
    "python3 scripts/document_pipeline.py",
    "python3 scripts/lane.py",
    "python3 scripts/git_land.py",
    "python3 -m lib.",
    "python -m lib.",
    "python3 -m routes.",
    "python -m routes.",
    "python3 -m scripts.",
    "python -m scripts.",
    "python3 -m tests.",
    "python -m tests.",
    "python3 -m serverctl_pkg.",
    "python -m serverctl_pkg.",
    "python3 -m tofu_search.",
    "python -m tofu_search.",
    "python3 -m llm_mcp.",
    "python -m llm_mcp.",
];

const RETIRED_PYTHON_PATH_PREFIXES: &[&str] = &[
    "lib/",
    "routes/",
    "serverctl_pkg/",
    "scripts/",
    "evaluations/",
    "llm-mcp/src/llm_mcp/",
    "src/llm_mcp/",
    "packages/tofu-search/tofu_search/",
];

const RETIRED_PYTHON_DOTTED_SYMBOLS: &[&str] = &[
    "from lib.",
    "lib.agent_core.",
    "lib.agent_loop.",
    "lib.tasks_pkg.",
    "lib.project_mod.",
];

fn is_retired_python_scan_target(path: &str) -> bool {
    if path.starts_with("docs/evidence/")
        || path == "docs/RUST_REWRITE_EVIDENCE.md"
        || path.starts_with("contracts/fixtures/")
    {
        return false;
    }
    is_scanned_markdown(path)
        || (path.starts_with("contracts/")
            && (path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")))
        || (path.starts_with("frontend/src/i18n/locales/") && path.ends_with(".json"))
        || (path.starts_with("scripts/") && path.ends_with(".mjs"))
}

fn find_retired_python_in_text(path: &str, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        for cmd in RETIRED_PYTHON_COMMANDS {
            if line.contains(cmd) {
                errors.push(format!("{path}:{lineno}: retired Python command `{cmd}`"));
            }
        }
        for sym in RETIRED_PYTHON_DOTTED_SYMBOLS {
            if line.contains(sym) {
                errors.push(format!(
                    "{path}:{lineno}: retired Python module reference `{sym}`"
                ));
            }
        }
        for token in line.split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
                )
        }) {
            let trimmed = token
                .split("::")
                .next()
                .unwrap_or(token)
                .trim_end_matches(['.', ':', ';']);
            if trimmed.ends_with(".py")
                && RETIRED_PYTHON_PATH_PREFIXES
                    .iter()
                    .any(|prefix| trimmed.starts_with(prefix))
            {
                errors.push(format!("{path}:{lineno}: retired Python path `{trimmed}`"));
            }
        }
    }
    errors
}

fn retired_python_errors(root: &Path, tracked: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    for path in tracked {
        if !is_retired_python_scan_target(path) {
            continue;
        }
        let text =
            fs::read_to_string(root.join(path)).map_err(|error| format!("{path}: {error}"))?;
        errors.extend(find_retired_python_in_text(path, &text));
    }
    Ok(errors)
}

fn print_report(
    stale: &BTreeMap<String, BTreeSet<String>>,
    fence_errors: &[String],
    catalog: &[String],
    retired_python: &[String],
) {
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
    if !fence_errors.is_empty() {
        println!("{} unbalanced code fence error(s)", fence_errors.len());
        for error in fence_errors.iter().take(20) {
            println!("  {error}");
        }
    }
    if !catalog.is_empty() {
        println!("{} catalog error(s)", catalog.len());
        for error in catalog.iter().take(20) {
            println!("  {error}");
        }
    }
    if !retired_python.is_empty() {
        println!("{} retired Python reference error(s)", retired_python.len());
        for error in retired_python.iter().take(20) {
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
        let text = "```bash\n`tests/old.py`\npytest -q tests/old.py\n```\n`tests/current`";
        let paths = extract_paths(text);
        assert!(!paths.contains("tests/old.py"));
        assert!(paths.contains("tests/current"));
    }

    #[test]
    fn unbalanced_code_fences_are_rejected_and_balanced_fences_pass() {
        assert_eq!(unbalanced_code_fence("```sh\necho hi\n```\n"), None);
        assert_eq!(
            unbalanced_code_fence("````markdown\n```sh\necho hi\n```\n````\n"),
            None
        );
        assert_eq!(
            unbalanced_code_fence("Inline ` ``` ` mention in prose.\n"),
            None
        );
        assert_eq!(
            unbalanced_code_fence("heading\n\n```sh\necho unclosed\n"),
            Some(3)
        );
        assert_eq!(unbalanced_code_fence("missing opener\n```\n"), Some(2));
    }

    #[test]
    fn scans_docs_and_all_agents_md_files_with_doc_relative_resolution() {
        let tracked: BTreeSet<String> = [
            "AGENTS.md".to_string(),
            "docs/README.md".to_string(),
            "packages/tofu-a/AGENTS.md".to_string(),
            "packages/tofu-a/tests/unit.rs".to_string(),
            "README.md".to_string(),
        ]
        .into_iter()
        .collect();

        let scanned = scanned_markdown_files(&tracked);
        assert_eq!(
            scanned,
            vec![
                "AGENTS.md",
                "README.md",
                "docs/README.md",
                "packages/tofu-a/AGENTS.md",
            ]
        );

        let root = tempfile::tempdir().expect("temp root");
        fs::create_dir_all(root.path().join("docs")).unwrap();
        fs::create_dir_all(root.path().join("packages/tofu-a/tests")).unwrap();
        fs::write(
            root.path().join("AGENTS.md"),
            "See `docs/README.md` and `lib/deleted.py`.\n",
        )
        .unwrap();
        fs::write(root.path().join("docs/README.md"), "Clean.\n").unwrap();
        fs::write(root.path().join("README.md"), "Clean.\n").unwrap();
        fs::write(
            root.path().join("packages/tofu-a/AGENTS.md"),
            "Verify `tests/unit.rs` and `tests/missing.rs`.\n",
        )
        .unwrap();
        fs::write(root.path().join("packages/tofu-a/tests/unit.rs"), "").unwrap();

        let MarkdownScan {
            stale,
            fence_errors,
        } = scan_markdown(root.path(), &tracked, &scanned).expect("scan markdown");
        assert!(fence_errors.is_empty());
        assert_eq!(
            stale.get("AGENTS.md").expect("root AGENTS stale"),
            &BTreeSet::from(["lib/deleted.py".to_string()])
        );
        assert_eq!(
            stale
                .get("packages/tofu-a/AGENTS.md")
                .expect("crate AGENTS stale"),
            &BTreeSet::from(["tests/missing.rs".to_string()])
        );
    }

    #[test]
    fn catalog_rejects_duplicate_and_missing_entries() {
        let tracked: BTreeSet<String> = [
            "contracts/a.json".to_string(),
            "contracts/unlisted.json".to_string(),
            "contracts/fixtures/ignored.json".to_string(),
            "docs/A.md".to_string(),
            "docs/UNLISTED.md".to_string(),
            "docs/AGENTS.md".to_string(),
            "docs/evidence/ignored.md".to_string(),
        ]
        .into_iter()
        .collect();
        let catalog = r#"{
            "contracts": [
                {"path": "contracts/a.json"},
                {"path": "contracts/a.json"}
            ],
            "authority": ["docs/A.md", "docs/MISSING.md"],
            "developer_guides": ["docs/A.md"]
        }"#;
        let errors = catalog_errors_from_str(catalog, &tracked).expect("parse catalog");
        assert!(errors
            .iter()
            .any(|err| err.contains("duplicate entry contracts/a.json")));
        assert!(errors
            .iter()
            .any(|err| err.contains("duplicate entry docs/A.md")));
        assert!(errors
            .iter()
            .any(|err| err.contains("names missing docs/MISSING.md")));
        assert!(errors.iter().any(|err| err
            .contains("missing catalog entry for tracked authority/contract docs/UNLISTED.md")));
        assert!(errors.iter().any(|err| err.contains(
            "missing catalog entry for tracked authority/contract contracts/unlisted.json"
        )));
        assert!(!errors
            .iter()
            .any(|err| err.contains("docs/evidence/ignored.md")));
        assert!(!errors.iter().any(|err| err.contains("docs/AGENTS.md")));
        assert!(!errors
            .iter()
            .any(|err| err.contains("contracts/fixtures/ignored.json")));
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

    #[test]
    fn retired_python_gate_catches_stale_paths_and_commands() {
        let errs = find_retired_python_in_text(
            "docs/GUIDE.md",
            "Run python3 serverctl.py restart and inspect `lib/pricing.py`.\n\
             Also check `from lib.agent_core.events import X` and `lib.tasks_pkg.worker`.\n\
             Clean reference: `packages/tofu-core-utils/src/pricing/`.\n",
        );
        assert_eq!(errs.len(), 5, "{errs:?}");
        assert!(errs[0].contains("python3 serverctl.py"));
        assert!(errs[1].contains("lib/pricing.py"));
        assert!(errs[2].contains("from lib."));
        assert!(errs[3].contains("lib.agent_core."));
        assert!(errs[4].contains("lib.tasks_pkg."));
        assert!(find_retired_python_in_text(
            "docs/GUIDE.md",
            "Run `tofu ctl restart` and see `packages/tofu-server/src/lib.rs`.\n"
        )
        .is_empty());
    }
}
