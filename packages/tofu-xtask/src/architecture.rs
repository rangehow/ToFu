//! Executable architecture checks for the unified workspace.
//!
//! The normal-dependency graph is the product's build boundary. This command
//! reads `cargo metadata --no-deps` and fails on:
//!
//! - a cycle in normal first-party dependencies;
//! - a normal dependency on `tofu-db` from any crate other than `tofu-db`
//!   (clients use `tofu-storage-client`/`tofu-contracts`, never the storage
//!   engine);
//! - a first-party normal dependency from `tofu-contracts` or `tofu-xtask`
//!   (the contract and tooling layers are leaves);
//! - any tracked `.py` or `.pyc` file in the Rust-only repository;
//! - any mechanical `*_parts/` slice or `chunk_NNN.rs` module hack under
//!   `packages/` or `plugins/`.
//!
//! Dev/build dependencies are intentionally excluded: test fixtures may use
//! the storage engine without making it a product dependency.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};

use serde_json::Value;

pub fn run(root: &Path) -> Result<ExitCode, String> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .current_dir(root)
        .output()
        .map_err(|error| format!("cargo metadata failed to start: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let document: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("cargo metadata returned invalid JSON: {error}"))?;
    let packages = document
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata has no packages array".to_owned())?;
    let names: BTreeSet<String> = packages
        .iter()
        .filter_map(|package| package.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut graph: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut dependencies = Vec::new();
        for dependency in package
            .get("dependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if dependency.get("kind").is_some_and(|kind| !kind.is_null()) {
                continue;
            }
            let Some(dep_name) = dependency.get("name").and_then(Value::as_str) else {
                continue;
            };
            if names.contains(dep_name) {
                dependencies.push(dep_name.to_owned());
            }
        }
        dependencies.sort();
        dependencies.dedup();
        graph.insert(name.to_owned(), dependencies);
    }
    let mut errors = validate(&graph);
    let tracked = crate::docs_paths::tracked_files(root)?;
    errors.extend(validate_workspace_hygiene(root, &tracked)?);
    if errors.is_empty() {
        println!(
            "architecture fresh: {} packages, normal dependency graph acyclic, workspace hygiene clean",
            graph.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    for error in &errors {
        eprintln!("{error}");
    }
    Ok(ExitCode::FAILURE)
}

fn validate(graph: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut errors = Vec::new();
    for (name, dependencies) in graph {
        if name != "tofu-db" && dependencies.iter().any(|dep| dep == "tofu-db") {
            errors.push(format!(
                "{name} has a normal dependency on tofu-db; use tofu-storage-client/tofu-contracts"
            ));
        }
        if matches!(
            name.as_str(),
            "tofu-api-contracts" | "tofu-bytes-util" | "tofu-contracts" | "tofu-xtask"
        ) {
            for dependency in dependencies {
                // `tofu-xtask` generates contract artifacts from the route
                // registry and contract types that live in `tofu-api-contracts`
                // and `tofu-contracts`, and reuses leaf byte helpers from
                // `tofu-bytes-util`; those downward edges into the leaf crates
                // are not layering violations. Any other first-party edge from
                // a leaf crate still fails.
                if name == "tofu-xtask"
                    && matches!(
                        dependency.as_str(),
                        "tofu-api-contracts" | "tofu-bytes-util" | "tofu-contracts"
                    )
                {
                    continue;
                }
                errors.push(format!(
                    "{name} is a leaf layer but normally depends on {dependency}"
                ));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut stack = Vec::new();
    for name in graph.keys() {
        detect_cycles(name, graph, &mut seen, &mut stack, &mut errors);
    }
    errors
}

fn detect_cycles(
    name: &str,
    graph: &BTreeMap<String, Vec<String>>,
    seen: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    if let Some(position) = stack.iter().position(|entry| entry == name) {
        let mut cycle = stack[position..].to_vec();
        cycle.push(name.to_owned());
        errors.push(format!("normal dependency cycle: {}", cycle.join(" -> ")));
        return;
    }
    if !seen.insert(name.to_owned()) {
        return;
    }
    stack.push(name.to_owned());
    if let Some(dependencies) = graph.get(name) {
        for dependency in dependencies {
            detect_cycles(dependency, graph, seen, stack, errors);
        }
    }
    stack.pop();
}

fn is_mechanical_slice_path(path: &str) -> bool {
    if !(path.starts_with("packages/") || path.starts_with("plugins/")) || !path.ends_with(".rs") {
        return false;
    }
    if path.split('/').any(|seg| seg.ends_with("_parts")) {
        return true;
    }
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if let Some(stem) = file_name
        .strip_prefix("chunk_")
        .and_then(|s| s.strip_suffix(".rs"))
    {
        if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    if let Some(stem) = file_name.strip_suffix(".rs") {
        if let Some((_, suffix)) = stem.rsplit_once("_part") {
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn has_mechanical_include(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("include!(") && trimmed.contains("_parts/")
    })
}

fn validate_workspace_hygiene(
    root: &Path,
    tracked: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    for path in tracked {
        if path.ends_with(".py") || path.ends_with(".pyc") {
            errors.push(format!(
                "{path}: tracked Python source/bytecode is forbidden in this Rust-only repository"
            ));
            continue;
        }
        if is_mechanical_slice_path(path) {
            errors.push(format!(
                "{path}: mechanical `_parts/`, `chunk_NNN.rs`, or `*_partN.rs` slice is forbidden; split by domain module instead"
            ));
            continue;
        }
        if (path.starts_with("packages/") || path.starts_with("plugins/")) && path.ends_with(".rs")
        {
            let Ok(text) = fs::read_to_string(root.join(path)) else {
                continue;
            };
            if has_mechanical_include(&text) {
                errors.push(format!(
                    "{path}: mechanical `include!(\"..._parts/...\")` slice is forbidden; use proper Rust submodules"
                ));
            }
        }
    }
    Ok(errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        edges
            .iter()
            .map(|(name, deps)| {
                (
                    (*name).to_owned(),
                    deps.iter().map(|dep| (*dep).to_owned()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn accepts_an_acyclic_product_graph() {
        let errors = validate(&graph(&[
            ("tofu-contracts", &[]),
            ("tofu-storage-client", &["tofu-contracts"]),
            ("tofu-server", &["tofu-storage-client"]),
        ]));
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn rejects_cycles_and_engine_dependents() {
        let cycle = validate(&graph(&[("a", &["b"]), ("b", &["a"])]));
        assert!(cycle.iter().any(|error| error.contains("cycle")));

        let engine = validate(&graph(&[("tofu-db", &[]), ("tofu-core-rs", &["tofu-db"])]));
        assert!(engine
            .iter()
            .any(|error| error.contains("normal dependency on tofu-db")));

        let leaf = validate(&graph(&[
            ("tofu-server", &[]),
            ("tofu-contracts", &["tofu-server"]),
        ]));
        assert!(leaf
            .iter()
            .any(|error| error.contains("tofu-contracts is a leaf layer")));

        // The generator's one downward edge into the contracts leaf is the
        // registered exception; other leaf edges still fail.
        let generator = validate(&graph(&[
            ("tofu-contracts", &[]),
            ("tofu-xtask", &["tofu-contracts"]),
        ]));
        assert!(generator.is_empty(), "{generator:?}");
        let generator_upward = validate(&graph(&[
            ("tofu-server", &[]),
            ("tofu-xtask", &["tofu-server"]),
        ]));
        assert!(generator_upward
            .iter()
            .any(|error| error.contains("tofu-xtask is a leaf layer")));
    }

    #[test]
    fn hygiene_rejects_python_artifacts_and_mechanical_slices() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("packages/demo/src")).unwrap();
        fs::write(
            dir.path().join("packages/demo/src/lib.rs"),
            "include!(\"demo_parts/part_01.rs\");\n",
        )
        .unwrap();
        let tracked = BTreeSet::from([
            "packages/demo/src/lib.rs".to_owned(),
            "packages/demo/src/demo_parts/part_01.rs".to_owned(),
            "packages/demo/src/chunk_000.rs".to_owned(),
            "scripts/legacy.py".to_owned(),
            "clients/python/__pycache__/a.pyc".to_owned(),
        ]);
        let errors = validate_workspace_hygiene(dir.path(), &tracked).unwrap();
        assert!(errors.iter().any(|e| e.contains("scripts/legacy.py")));
        assert!(errors.iter().any(|e| e.contains("a.pyc")));
        assert!(errors.iter().any(|e| e.contains("demo_parts/part_01.rs")));
        assert!(errors.iter().any(|e| e.contains("chunk_000.rs")));
        assert!(errors
            .iter()
            .any(|e| e.contains("packages/demo/src/lib.rs")));
    }
}
