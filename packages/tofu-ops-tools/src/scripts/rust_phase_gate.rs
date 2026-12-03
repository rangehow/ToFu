#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/rust_phase_gate.py`.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

const PACKAGES: &str = "packages";
const INVENTORY_PATH: &str = "output/rust_rewrite/inventory.json";
const INVENTORY_GENERATOR: &str = "output/rust_rewrite/measure_inventory.py";
const PRODUCT_NAME: &str = "tofu";
const DEFAULT_CONTRACT: &str = "tofu.rust-phase-gate/v1";
const DEFAULT_EVIDENCE_DOC: &str = "docs/RUST_REWRITE_EVIDENCE.md";
const DEFAULT_PHASE_SECTION: &str = "### Phased plan";

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn is_template(path: &str) -> bool {
    path.contains('<') || path.contains('>')
}

fn under(path: &str, declared: &str) -> bool {
    let base = declared.trim_end_matches('/');
    path == base
        || (path.len() > base.len()
            && path.starts_with(base)
            && path.as_bytes()[base.len()] == b'/')
}

fn posix_join_norm(base: &str, rel: &str) -> String {
    let combined = if rel.starts_with('/') {
        rel.to_string()
    } else if base.is_empty() || base.ends_with('/') {
        format!("{base}{rel}")
    } else {
        format!("{base}/{rel}")
    };
    posix_normpath(&combined)
}

fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last().copied() == Some("..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut result = "/".repeat(initial_slashes);
    result.push_str(&comps.join("/"));
    if result.is_empty() {
        ".".to_string()
    } else {
        result
    }
}

fn entry_path(entry: &Value) -> &str {
    entry.get("path").and_then(Value::as_str).unwrap_or("")
}

fn entry_test_count(entry: &Value) -> i64 {
    entry.get("testCount").and_then(Value::as_i64).unwrap_or(0)
}

fn entry_kind(entry: &Value) -> &str {
    entry.get("kind").and_then(Value::as_str).unwrap_or("")
}

fn entry_language(entry: &Value) -> &str {
    entry.get("language").and_then(Value::as_str).unwrap_or("")
}

fn entry_has_surface(entry: &Value, surface: &str) -> bool {
    entry
        .get("surfaces")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(surface)))
}

fn select_files(entries: &[Value], declared: &[String]) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| {
            let p = entry_path(entry);
            declared.iter().any(|d| under(p, d))
        })
        .cloned()
        .collect()
}

fn totals(entries: &[Value]) -> Value {
    let tests: i64 = entries.iter().map(entry_test_count).sum();
    json!({
        "files": entries.len(),
        "tests": tests,
    })
}

fn kind_totals(entries: &[Value], kind: &str) -> Value {
    let mut files: usize = 0;
    let mut tests: i64 = 0;
    for entry in entries {
        if entry_kind(entry) == kind {
            files += 1;
            tests += entry_test_count(entry);
        }
    }
    json!({ "files": files, "tests": tests })
}

fn surface_totals(entries: &[Value], surface: &str) -> Value {
    let mut files: usize = 0;
    let mut tests: i64 = 0;
    for entry in entries {
        if entry_has_surface(entry, surface) {
            files += 1;
            tests += entry_test_count(entry);
        }
    }
    json!({ "files": files, "tests": tests })
}

fn git_ls_files(root: &Path, sub_path: &str) -> RpcResult<Vec<String>> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            sub_path,
        ])
        .current_dir(root)
        .output()
        .map_err(|e| RpcError::runtime_error(format!("git ls-files failed: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RpcError::runtime_error(if stderr.is_empty() {
            format!("git ls-files exited {:?}", output.status.code())
        } else {
            stderr
        }));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut set = BTreeSet::new();
    for item in text.split('\0') {
        if !item.is_empty() && root.join(item).is_file() {
            set.insert(item.to_string());
        }
    }
    Ok(set.into_iter().collect())
}

fn is_direct_crate_manifest(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("packages/") else {
        return false;
    };
    let Some(name) = rest.strip_suffix("/Cargo.toml") else {
        return false;
    };
    !name.is_empty() && !name.contains('/')
}

fn crate_manifests(root: &Path) -> RpcResult<Vec<String>> {
    if !root.join(".git").exists() {
        let pkg_dir = root.join(PACKAGES);
        let mut results = Vec::new();
        if let Ok(entries) = fs::read_dir(&pkg_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("Cargo.toml").is_file() {
                    if let Some(name) = entry.file_name().to_str() {
                        results.push(format!("{PACKAGES}/{name}/Cargo.toml"));
                    }
                }
            }
        }
        results.sort();
        return Ok(results);
    }
    let tracked = git_ls_files(root, PACKAGES)?;
    Ok(tracked
        .into_iter()
        .filter(|p| is_direct_crate_manifest(p))
        .collect())
}

fn workspace_members(root: &Path) -> RpcResult<BTreeSet<String>> {
    let manifest = root.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(BTreeSet::new());
    }
    let text = fs::read_to_string(&manifest)
        .map_err(|e| RpcError::os_error(format!("failed to read {}: {e}", manifest.display())))?;
    let parsed: toml::Value = toml::from_str(&text)
        .map_err(|e| RpcError::value_error(format!("invalid Cargo.toml: {e}")))?;
    let mut out = BTreeSet::new();
    if let Some(members) = parsed
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("members"))
        .and_then(toml::Value::as_array)
    {
        for item in members {
            if let Some(s) = item.as_str() {
                out.insert(s.trim_end_matches('/').to_string());
            }
        }
    }
    Ok(out)
}

fn collect_path_deps_from_table(table: &Value, crate_dir: &str, out: &mut BTreeSet<String>) {
    if let Some(map) = table.as_object() {
        for spec in map.values() {
            if let Some(path_str) = spec
                .as_object()
                .and_then(|o| o.get("path"))
                .and_then(Value::as_str)
            {
                if !path_str.is_empty() {
                    out.insert(posix_join_norm(crate_dir, path_str));
                }
            }
        }
    }
}

fn path_dependencies(data: &Value, crate_dir: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = data.get(key) {
            collect_path_deps_from_table(tbl, crate_dir, &mut found);
        }
    }
    if let Some(targets) = data.get("target").and_then(Value::as_object) {
        for target in targets.values() {
            for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = target.get(key) {
                    collect_path_deps_from_table(tbl, crate_dir, &mut found);
                }
            }
        }
    }
    if let Some(ws_deps) = data
        .get("workspace")
        .and_then(Value::as_object)
        .and_then(|ws| ws.get("dependencies"))
    {
        collect_path_deps_from_table(ws_deps, crate_dir, &mut found);
    }
    found.into_iter().collect()
}

fn crate_tokens(root: &Path, data: &Value, crate_dir: &str) -> Vec<String> {
    let mut tokens = BTreeSet::new();
    tokens.insert(crate_dir.to_string());
    if let Some(name) = data
        .get("package")
        .and_then(Value::as_object)
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
    {
        if !name.is_empty() {
            tokens.insert(name.to_string());
            if root.join(crate_dir).join("src/lib.rs").is_file() {
                tokens.insert(name.replace('-', "_"));
            }
        }
    }
    if let Some(lib_name) = data
        .get("lib")
        .and_then(Value::as_object)
        .and_then(|l| l.get("name"))
        .and_then(Value::as_str)
    {
        if !lib_name.is_empty() {
            tokens.insert(lib_name.to_string());
        }
    }
    if let Some(bins) = data.get("bin").and_then(Value::as_array) {
        for binary in bins {
            if let Some(bin_name) = binary
                .as_object()
                .and_then(|b| b.get("name"))
                .and_then(Value::as_str)
            {
                if !bin_name.is_empty() {
                    tokens.insert(bin_name.to_string());
                }
            }
        }
    }
    tokens.remove(PRODUCT_NAME);
    tokens.into_iter().collect()
}

fn grep_references(
    root: &Path,
    crate_dir: &str,
    tokens: &[String],
) -> RpcResult<(Vec<String>, Vec<String>)> {
    if !root.join(".git").exists() || tokens.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut cmd = Command::new("git");
    cmd.args(["grep", "-l", "-I", "-F"]);
    for token in tokens {
        cmd.args(["-e", token]);
    }
    cmd.args([
        "--",
        ".",
        &format!(":(exclude){crate_dir}/"),
        ":(exclude)Cargo.lock",
    ]);
    let output = cmd
        .current_dir(root)
        .output()
        .map_err(|e| RpcError::runtime_error(format!("git grep failed: {e}")))?;
    let code = output.status.code().unwrap_or(-1);
    if code != 0 && code != 1 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RpcError::runtime_error(if stderr.is_empty() {
            format!("git grep exited {code}")
        } else {
            stderr
        }));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut code_refs = BTreeSet::new();
    let mut doc_refs = BTreeSet::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with("docs/") {
            doc_refs.insert(line.to_string());
        } else {
            code_refs.insert(line.to_string());
        }
    }
    Ok((
        code_refs.into_iter().collect(),
        doc_refs.into_iter().collect(),
    ))
}

fn crate_report(root: &Path) -> RpcResult<(Vec<Value>, Vec<String>)> {
    let manifests = crate_manifests(root)?;
    let members = workspace_members(root)?;
    let mut parsed: BTreeMap<String, Value> = BTreeMap::new();
    let mut errors = Vec::new();
    for path in manifests {
        let crate_dir = path.rsplit_once('/').map_or("", |(dir, _)| dir).to_string();
        let raw = fs::read_to_string(root.join(&path))
            .map_err(|e| RpcError::os_error(format!("failed to read {path}: {e}")))?;
        match toml::from_str::<toml::Value>(&raw) {
            Ok(toml_val) => {
                let json_val = serde_json::to_value(toml_val)
                    .map_err(|e| RpcError::value_error(format!("toml conversion error: {e}")))?;
                parsed.insert(crate_dir, json_val);
            }
            Err(err) => {
                errors.push(format!("crate manifest {path} is not valid TOML: {err}"));
            }
        }
    }
    let mut rows = Vec::with_capacity(parsed.len());
    for (crate_dir, data) in &parsed {
        let pkg_name = data
            .get("package")
            .and_then(Value::as_object)
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate_dir.rsplit('/').next().unwrap_or(crate_dir));
        let dependencies = path_dependencies(data, crate_dir);
        let tokens = crate_tokens(root, data, crate_dir);
        let (code_refs, doc_refs) = grep_references(root, crate_dir, &tokens)?;
        let referenced_crates: Vec<String> = dependencies
            .iter()
            .filter(|dep| parsed.contains_key(*dep))
            .cloned()
            .collect();
        let referenced = !code_refs.is_empty();
        rows.push(json!({
            "name": pkg_name,
            "path": crate_dir,
            "manifest": format!("{crate_dir}/Cargo.toml"),
            "workspaceMember": members.contains(crate_dir),
            "pathDependencies": dependencies,
            "referencedCrates": referenced_crates,
            "referenced": referenced,
            "codeReferences": code_refs,
            "docReferences": doc_refs,
        }));
    }
    Ok((rows, errors))
}

fn committed(root: &Path, path: &str) -> bool {
    if !root.join(".git").exists() {
        return false;
    }
    Command::new("git")
        .args(["ls-files", "--cached", "-z", "--", path])
        .current_dir(root)
        .output()
        .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
}

fn inventory_report(root: &Path) -> Value {
    json!({
        "path": INVENTORY_PATH,
        "generator": INVENTORY_GENERATOR,
        "tracked": committed(root, INVENTORY_PATH),
        "present": root.join(INVENTORY_PATH).is_file(),
        "refresh": format!("python3 {INVENTORY_GENERATOR}"),
        "policy": "generated artifact under the gitignored /output/ workspace; never committed. Whoever changes the inventory tables runs the refresh command from the repository root. This gate measures progress from tracked sources and never reads it.",
    })
}

fn check_failures(rows: &[Value]) -> Vec<String> {
    let mut failures = Vec::new();
    for row in rows {
        let phase = row.get("phase").and_then(Value::as_i64).unwrap_or(0);
        if let Some(declared) = row.get("declared").and_then(Value::as_array) {
            for item in declared {
                let exists = item.get("exists").and_then(Value::as_bool).unwrap_or(false);
                if exists {
                    continue;
                }
                let path = item.get("path").and_then(Value::as_str).unwrap_or("");
                let template = item
                    .get("template")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if template {
                    failures.push(format!(
                        "phase {phase}: declared gate path {} is a template, not a concrete directory; the plan names each owner's subset, so the gate cannot be measured here",
                        py_repr_str(path)
                    ));
                } else {
                    failures.push(format!(
                        "phase {phase}: declared gate path {} is absent",
                        py_repr_str(path)
                    ));
                }
            }
        }
        let bb_files = row
            .get("blackBox")
            .and_then(|bb| bb.get("files"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if bb_files == 0 {
            failures.push(format!(
                "phase {phase}: no black-box test file under the declared gate paths, so nothing can run against a server URL today"
            ));
        }
    }
    failures
}

fn build_report(payload: &Value) -> RpcResult<Value> {
    let manifest = payload
        .get("manifest")
        .ok_or_else(|| RpcError::value_error("missing manifest"))?;
    let manifest_files = manifest
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("manifest.files must be an array"))?;
    let extras = payload
        .get("extras")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing root"))?;
    let root = Path::new(root_str);
    let phases = payload
        .get("phases")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("phases must be an array"))?;
    let surfaces: Vec<String> = payload
        .get("surfaces")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let contract = payload
        .get("contract")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CONTRACT);
    let evidence_doc = payload
        .get("evidence_doc")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_EVIDENCE_DOC);
    let phase_section = payload
        .get("phase_section")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PHASE_SECTION);

    let mut entries = Vec::with_capacity(manifest_files.len() + extras.len());
    entries.extend(manifest_files.iter().cloned());
    entries.extend(extras.iter().cloned());

    let mut rows = Vec::with_capacity(phases.len());
    for gate in phases {
        let phase_num = gate.get("phase").and_then(Value::as_i64).unwrap_or(0);
        let title = gate.get("title").and_then(Value::as_str).unwrap_or("");
        let gate_declared = gate
            .get("declared")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut declared_rows = Vec::with_capacity(gate_declared.len());
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        for path_val in gate_declared {
            let path = path_val.as_str().unwrap_or("");
            let matched = select_files(&entries, &[path.to_string()]);
            declared_rows.push(json!({
                "path": path,
                "exists": root.join(path).exists(),
                "template": is_template(path),
                "files": matched.len(),
            }));
            for entry in matched {
                let ep = entry_path(&entry).to_string();
                if seen.insert(ep) {
                    selected.push(entry);
                }
            }
        }
        let missing: Vec<String> = declared_rows
            .iter()
            .filter(|item| !item.get("exists").and_then(Value::as_bool).unwrap_or(false))
            .filter_map(|item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        let py_selected: Vec<Value> = selected
            .iter()
            .filter(|e| entry_language(e) == "python")
            .cloned()
            .collect();
        let mut by_surface = Map::new();
        for surface in &surfaces {
            by_surface.insert(surface.clone(), surface_totals(&selected, surface));
        }
        let bb_files: Vec<String> = selected
            .iter()
            .filter(|e| entry_kind(e) == "black-box")
            .map(|e| entry_path(e).to_string())
            .collect();
        let tests_sum: i64 = selected.iter().map(entry_test_count).sum();
        rows.push(json!({
            "phase": phase_num,
            "title": title,
            "declared": declared_rows,
            "missing": missing,
            "files": selected.len(),
            "tests": tests_sum,
            "blackBox": kind_totals(&selected, "black-box"),
            "whiteBox": kind_totals(&selected, "white-box"),
            "pythonWhiteBox": kind_totals(&py_selected, "white-box"),
            "bySurface": Value::Object(by_surface),
            "blackBoxFiles": bb_files,
        }));
    }

    let (crates, crate_errors) = crate_report(root)?;
    let inventory = inventory_report(root);
    let py_entries: Vec<Value> = entries
        .iter()
        .filter(|e| entry_language(e) == "python")
        .cloned()
        .collect();
    let python_white_box = kind_totals(&py_entries, "white-box");
    let mut failures = check_failures(&rows);
    failures.extend(crate_errors);

    let measurable_phases = rows
        .iter()
        .filter(|row| {
            let no_missing = row
                .get("missing")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            let has_bb = row
                .get("blackBox")
                .and_then(|bb| bb.get("files"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0;
            no_missing && has_bb
        })
        .count();
    let crates_ws = crates
        .iter()
        .filter(|c| {
            c.get("workspaceMember")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let crates_ref = crates
        .iter()
        .filter(|c| {
            c.get("referenced")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let classified_tests: i64 = manifest_files.iter().map(entry_test_count).sum();
    let extras_tests: i64 = extras.iter().map(entry_test_count).sum();
    let parity_external = manifest
        .get("parityExternal")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let summary = json!({
        "phases": rows.len(),
        "measurablePhases": measurable_phases,
        "crates": crates.len(),
        "cratesWorkspaceMembers": crates_ws,
        "cratesReferenced": crates_ref,
        "classifiedFiles": manifest_files.len(),
        "classifiedTests": classified_tests,
        "pendingPythonFiles": python_white_box["files"],
        "pendingPythonTests": python_white_box["tests"],
        "parityExternal": parity_external.len(),
        "inventoryPresent": inventory["present"],
    });

    Ok(json!({
        "contract": contract,
        "authority": { "doc": evidence_doc, "section": phase_section },
        "classification": {
            "files": manifest_files.len(),
            "tests": classified_tests,
            "blackBox": kind_totals(manifest_files, "black-box"),
            "whiteBox": kind_totals(manifest_files, "white-box"),
            "outsideManifestScope": {
                "files": extras.len(),
                "tests": extras_tests,
            },
        },
        "summary": summary,
        "pending": {
            "pythonWhiteBox": python_white_box,
            "note": "white-box Python tests across tests/ and the declared package suites are the cases that must be rewritten as Rust tests when their phase owner moves; frontend JS tests stay white-box but do not move",
        },
        "parityExternal": parity_external,
        "crates": crates,
        "inventory": inventory,
        "phases": rows,
        "check": { "ok": failures.is_empty(), "failures": failures },
    }))
}

fn counts_str(totals: &Value) -> String {
    let f = totals.get("files").and_then(Value::as_i64).unwrap_or(0);
    let t = totals.get("tests").and_then(Value::as_i64).unwrap_or(0);
    format!("{f}f/{t}t")
}

fn render_report(report: &Value, surfaces: &[String]) -> String {
    let classification = &report["classification"];
    let auth_doc = report["authority"]["doc"].as_str().unwrap_or("");
    let auth_sec = report["authority"]["section"].as_str().unwrap_or("");
    let inv_path = report["inventory"]["path"].as_str().unwrap_or("");
    let inv_present = report["inventory"]["present"].as_bool().unwrap_or(false);
    let inv_tracked = report["inventory"]["tracked"].as_bool().unwrap_or(false);

    let mut lines = vec![
        "Rust rewrite phase gate".to_string(),
        format!(
            "Authority: {auth_doc} {} — a phase is done when its parity gate passes against the Rust implementation",
            py_repr_str(auth_sec)
        ),
        format!(
            "Classification (scripts/gen_test_classification.py): {} test files / {} tests; black-box {}, white-box {}",
            classification["files"].as_i64().unwrap_or(0),
            classification["tests"].as_i64().unwrap_or(0),
            counts_str(&classification["blackBox"]),
            counts_str(&classification["whiteBox"]),
        ),
        format!(
            "Pending Python-side gate cases: {} white-box tests still to rewrite as Rust (frontend JS excluded)",
            counts_str(&report["pending"]["pythonWhiteBox"]),
        ),
        format!(
            "Rust crates: {} present, {} workspace members, {} referenced by tracked code",
            report["summary"]["crates"].as_i64().unwrap_or(0),
            report["summary"]["cratesWorkspaceMembers"].as_i64().unwrap_or(0),
            report["summary"]["cratesReferenced"].as_i64().unwrap_or(0),
        ),
        format!(
            "Inventory {inv_path}: {} ({}; generated, not read here)",
            if inv_present { "present" } else { "absent" },
            if inv_tracked { "committed" } else { "not committed" },
        ),
        String::new(),
        "Phase coverage".to_string(),
        format!(
            "{:<6}{:<34}{:>6}{:>7}{:>16}{:>16}",
            "Phase", "Plan row", "Files", "Tests", "Black-box", "White-box"
        ),
    ];

    let phases = report["phases"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for row in phases {
        let phase = row["phase"].as_i64().unwrap_or(0);
        let title = row["title"].as_str().unwrap_or("");
        let files = row["files"].as_i64().unwrap_or(0);
        let tests = row["tests"].as_i64().unwrap_or(0);
        lines.push(format!(
            "{:<6}{:<34}{:>6}{:>7}{:>16}{:>16}",
            phase,
            title,
            files,
            tests,
            counts_str(&row["blackBox"]),
            counts_str(&row["whiteBox"]),
        ));
    }

    lines.push(String::new());
    lines.push("Per-surface counts (files/tests; a file can carry several surfaces)".to_string());
    let mut surface_header = format!("{:<6}", "Phase");
    for surface in surfaces {
        let _ = write!(surface_header, "{surface:>16}");
    }
    lines.push(surface_header);
    for row in phases {
        let phase = row["phase"].as_i64().unwrap_or(0);
        let mut line = format!("{phase:<6}");
        for surface in surfaces {
            let _ = write!(line, "{:>16}", counts_str(&row["bySurface"][surface]));
        }
        lines.push(line);
    }

    lines.push(String::new());
    lines.push("Declared gate paths".to_string());
    lines.push(format!(
        "{:<6}{:<36}{:>6}  Status",
        "Phase", "Path", "Files"
    ));
    for row in phases {
        let phase = row["phase"].as_i64().unwrap_or(0);
        if let Some(declared) = row["declared"].as_array() {
            for item in declared {
                let path = item["path"].as_str().unwrap_or("");
                let files = item["files"].as_i64().unwrap_or(0);
                let exists = item["exists"].as_bool().unwrap_or(false);
                let template = item["template"].as_bool().unwrap_or(false);
                let status = if exists {
                    "present"
                } else if template {
                    "MISSING (template, not a concrete directory)"
                } else {
                    "MISSING"
                };
                lines.push(format!("{phase:<6}{path:<36}{files:>6}  {status}"));
            }
        }
    }

    let mut missing_items: Vec<(i64, String)> = Vec::new();
    for row in phases {
        let phase = row["phase"].as_i64().unwrap_or(0);
        if let Some(missing) = row["missing"].as_array() {
            for p in missing {
                if let Some(s) = p.as_str() {
                    missing_items.push((phase, s.to_string()));
                }
            }
        }
    }
    lines.push(String::new());
    lines.push(format!("Missing declared paths: {}", missing_items.len()));
    for (phase, path) in missing_items {
        lines.push(format!("  phase {phase}: {path}"));
    }

    lines.push(String::new());
    lines.push("Rust crates (packages/*/Cargo.toml)".to_string());
    lines.push(format!(
        "{:<28}{:>10}{:>11}{:>10}{:>10}",
        "Crate", "Workspace", "Referenced", "Code refs", "Path deps"
    ));
    if let Some(crates) = report["crates"].as_array() {
        for crate_row in crates {
            let name = crate_row["name"].as_str().unwrap_or("");
            let ws = if crate_row["workspaceMember"].as_bool().unwrap_or(false) {
                "yes"
            } else {
                "no"
            };
            let referenced = if crate_row["referenced"].as_bool().unwrap_or(false) {
                "yes"
            } else {
                "no"
            };
            let code_refs = crate_row["codeReferences"].as_array().map_or(0, Vec::len);
            let path_deps = crate_row["pathDependencies"].as_array().map_or(0, Vec::len);
            lines.push(format!(
                "{name:<28}{ws:>10}{referenced:>11}{code_refs:>10}{path_deps:>10}"
            ));
        }
    }

    lines.join("\n")
}

fn render_check(report: &Value) -> String {
    let failures: Vec<&str> = report["check"]["failures"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if failures.is_empty() {
        return "Check: PASS — every declared gate path exists and every phase has a black-box test file".to_string();
    }
    let mut lines = Vec::with_capacity(failures.len() + 1);
    lines.push(format!("Check: FAIL — {} finding(s)", failures.len()));
    for failure in failures {
        lines.push(format!("  {failure}"));
    }
    lines.join("\n")
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "select_files" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("entries must be an array"))?;
            let declared: Vec<String> = payload
                .get("declared")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("declared must be an array"))?
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            Ok(Value::Array(select_files(entries, &declared)))
        }
        "totals" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("entries must be an array"))?;
            Ok(totals(entries))
        }
        "kind_totals" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("entries must be an array"))?;
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("kind must be a string"))?;
            Ok(kind_totals(entries, kind))
        }
        "surface_totals" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("entries must be an array"))?;
            let surface = payload
                .get("surface")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("surface must be a string"))?;
            Ok(surface_totals(entries, surface))
        }
        "workspace_members" => {
            let root = payload
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("root must be a string"))?;
            let members: Vec<String> = workspace_members(Path::new(root))?.into_iter().collect();
            Ok(json!(members))
        }
        "path_dependencies" => {
            let data = payload
                .get("data")
                .ok_or_else(|| RpcError::value_error("missing data"))?;
            let crate_dir = payload
                .get("crate_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("crate_dir must be a string"))?;
            Ok(json!(path_dependencies(data, crate_dir)))
        }
        "crate_tokens" => {
            let root = payload
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("root must be a string"))?;
            let data = payload
                .get("data")
                .ok_or_else(|| RpcError::value_error("missing data"))?;
            let crate_dir = payload
                .get("crate_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("crate_dir must be a string"))?;
            Ok(json!(crate_tokens(Path::new(root), data, crate_dir)))
        }
        "crate_report" => {
            let root = payload
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("root must be a string"))?;
            let (rows, errors) = crate_report(Path::new(root))?;
            Ok(json!({ "rows": rows, "errors": errors }))
        }
        "inventory_report" => {
            let root = payload
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("root must be a string"))?;
            Ok(inventory_report(Path::new(root)))
        }
        "check_failures" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("rows must be an array"))?;
            Ok(json!(check_failures(rows)))
        }
        "build_report" => build_report(payload),
        "render" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let surfaces: Vec<String> = payload
                .get("surfaces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(render_report(report, &surfaces)))
        }
        "render_check" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            Ok(Value::String(render_check(report)))
        }
        "selected_phases" => {
            let phases = payload
                .get("phases")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("phases must be an array"))?;
            let requested = payload.get("requested").and_then(Value::as_array);
            match requested {
                Some(req) if !req.is_empty() => {
                    let wanted: HashSet<i64> = req.iter().filter_map(Value::as_i64).collect();
                    let filtered: Vec<Value> = phases
                        .iter()
                        .filter(|p| p.as_i64().is_some_and(|n| wanted.contains(&n)))
                        .cloned()
                        .collect();
                    Ok(Value::Array(filtered))
                }
                _ => Ok(Value::Array(phases.clone())),
            }
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.rust_phase_gate op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normpath_resolves_relative_crate_dependencies() {
        assert_eq!(posix_join_norm("packages/b", "../a"), "packages/a");
        assert_eq!(posix_join_norm("packages/b", "./sub/../a"), "packages/b/a");
        assert_eq!(posix_normpath("//a/b/../c"), "//a/c");
    }

    #[test]
    fn under_rejects_sibling_prefix() {
        assert!(under("tests/sse/test_http.py", "tests/sse"));
        assert!(under("tests/sse", "tests/sse/"));
        assert!(!under("tests/sse_extra/test_prefix.py", "tests/sse"));
    }

    #[test]
    fn build_report_and_render_synthetic() {
        let dir =
            std::env::temp_dir().join(format!("tofu-rust-phase-gate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tests/sse")).unwrap();
        fs::create_dir_all(dir.join("packages/a")).unwrap();
        fs::write(
            dir.join("packages/a/Cargo.toml"),
            "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"packages/a\"]\n",
        )
        .unwrap();

        let payload = json!({
            "manifest": {
                "files": [
                    {
                        "path": "tests/sse/test_http.py",
                        "language": "python",
                        "testCount": 3,
                        "kind": "black-box",
                        "surfaces": ["http", "sse"]
                    },
                    {
                        "path": "tests/sse/test_internal.py",
                        "language": "python",
                        "testCount": 2,
                        "kind": "white-box",
                        "surfaces": []
                    }
                ]
            },
            "extras": [],
            "root": dir.to_string_lossy(),
            "phases": [
                {"phase": 1, "title": "Gate 1", "declared": ["tests/sse"]},
                {"phase": 2, "title": "Gate 2", "declared": ["tests/absent"]}
            ],
            "surfaces": ["http", "sse", "process"]
        });

        let report = dispatch("build_report", &payload).unwrap();
        assert_eq!(report["summary"]["crates"], 1);
        assert_eq!(report["summary"]["cratesWorkspaceMembers"], 1);
        assert_eq!(report["check"]["ok"], false);
        let failures = report["check"]["failures"].as_array().unwrap();
        assert!(failures
            .iter()
            .any(|f| f.as_str().unwrap().contains("'tests/absent'")));

        let rendered = dispatch(
            "render",
            &json!({"report": report, "surfaces": ["http", "sse", "process"]}),
        )
        .unwrap();
        let text = rendered.as_str().unwrap();
        assert!(text.contains("Phase coverage"));
        assert!(text.contains("Declared gate paths"));
        assert!(text.contains("crate-a"));

        let check_txt = dispatch("render_check", &json!({"report": report})).unwrap();
        assert!(check_txt.as_str().unwrap().starts_with("Check: FAIL"));

        let _ = fs::remove_dir_all(&dir);
    }
}
