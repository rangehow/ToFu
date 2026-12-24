//! Behavior-based change-impact test planner and parallel executor.
//!
//! Computes the exact behavioral verification surface for a set of changed
//! repository files from three authoritative structural sources (zero magic
//! heuristics or tuning hyperparameters):
//! 1. Cargo workspace package ownership and reverse-dependency graph
//!    (`cargo metadata --locked --offline --no-deps`), distinguishing
//!    integration-test-only edits (`tests/<target>.rs`), doc-only edits,
//!    library/binary edits (owning crate + direct/transitive dependents), and
//!    root workspace manifest/lockfile edits.
//! 2. Cross-boundary contract and delivery rules (`contracts/`, `frontend/src/`,
//!    `scripts/deploy_*`, `tests/*.test.*`, `docs/`, `clients/typescript/`).
//! 3. Concurrent execution across all selected tracks (Rust via `test-parallel`,
//!    contract/doc/architecture gates, parallel frontend checks, Vitest
//!    `related` module-graph specs, and targeted Node/shell checks).

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceCrate {
    pub name: String,
    pub rel_dir: String,
    /// Normal and build dependencies participate in production builds.
    pub normal_deps: Vec<String>,
    pub dev_deps: Vec<String>,
    pub test_targets: BTreeSet<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WorkspaceGraph {
    pub crates: BTreeMap<String, WorkspaceCrate>,
    direct_rev_deps: BTreeMap<String, BTreeSet<String>>,
    direct_dev_rev_deps: BTreeMap<String, BTreeSet<String>>,
}

impl WorkspaceGraph {
    pub(crate) fn from_crates(items: Vec<WorkspaceCrate>) -> Self {
        let names: HashSet<String> = items.iter().map(|c| c.name.clone()).collect();
        let mut graph = Self::default();
        for item in items {
            for (deps, reverse) in [
                (&item.normal_deps, &mut graph.direct_rev_deps),
                (&item.dev_deps, &mut graph.direct_dev_rev_deps),
            ] {
                for dep in deps {
                    if names.contains(dep) {
                        reverse
                            .entry(dep.clone())
                            .or_default()
                            .insert(item.name.clone());
                    }
                }
            }
            graph.crates.insert(item.name.clone(), item);
        }
        graph
    }

    pub(crate) fn owner_of<'a>(&'a self, rel_path: &str) -> Option<&'a WorkspaceCrate> {
        let mut best: Option<&WorkspaceCrate> = None;
        for item in self.crates.values() {
            let prefix = format!("{}/", item.rel_dir);
            if (rel_path == item.rel_dir || rel_path.starts_with(&prefix))
                && best.is_none_or(|prev| item.rel_dir.len() > prev.rel_dir.len())
            {
                best = Some(item);
            }
        }
        best
    }

    /// Ship uses this graph, which only follows normal and build edges.
    pub(crate) fn dependents_of(&self, crate_name: &str, transitive: bool) -> BTreeSet<String> {
        if !transitive {
            return self
                .direct_rev_deps
                .get(crate_name)
                .cloned()
                .unwrap_or_default();
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(direct) = self.direct_rev_deps.get(crate_name) {
            for dep in direct {
                if visited.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(next) = self.direct_rev_deps.get(&curr) {
                for dep in next {
                    if visited.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
        visited
    }

    /// Cargo does not propagate a package's dev-dependencies to its users.
    /// Compute build reachability first, then select test consumers as leaves.
    fn test_dependents_of(&self, crate_name: &str, transitive: bool) -> BTreeSet<String> {
        let builds = self.dependents_of(crate_name, transitive);
        let mut selected = self
            .direct_dev_rev_deps
            .get(crate_name)
            .cloned()
            .unwrap_or_default();
        if transitive {
            for dep in &builds {
                if let Some(consumers) = self.direct_dev_rev_deps.get(dep) {
                    selected.extend(consumers.iter().cloned());
                }
            }
        }
        selected.extend(builds);
        selected.remove(crate_name);
        selected
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CliOptions {
    pub help: bool,
    pub base: Option<String>,
    pub files: Vec<String>,
    pub plan_only: bool,
    pub json: bool,
    pub transitive_dependents: bool,
    pub direct_only: bool,
    pub test_args: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BehaviorPlan {
    pub changed_files: Vec<String>,
    pub full_workspace: bool,
    /// Crates whose full unit + integration suites should run.
    pub rust_packages: BTreeSet<String>,
    /// Targeted integration tests (`crate -> {test_name}`), used when only an
    /// integration test file or specific cross-boundary contract changed.
    pub rust_targets: BTreeMap<String, BTreeSet<String>>,
    pub xtask_gates: BTreeSet<String>,
    pub frontend_checks: BTreeSet<String>,
    pub vitest_related: BTreeSet<String>,
    pub node_tests: BTreeSet<String>,
    pub shell_syntax_checks: BTreeSet<String>,
    pub run_ts_sdk: bool,
    pub reasons: Vec<String>,
}

impl BehaviorPlan {
    pub(crate) fn is_empty(&self) -> bool {
        !self.full_workspace
            && self.rust_packages.is_empty()
            && self.rust_targets.is_empty()
            && self.xtask_gates.is_empty()
            && self.frontend_checks.is_empty()
            && self.vitest_related.is_empty()
            && self.node_tests.is_empty()
            && self.shell_syntax_checks.is_empty()
            && !self.run_ts_sdk
    }

    pub(crate) fn rust_parallel_args(&self, extra_test_args: &[String]) -> Option<Vec<String>> {
        if self.full_workspace {
            let mut args = vec![
                "--with-server-test-authority".to_owned(),
                "-p".to_owned(),
                "tofu-db".to_owned(),
                "--then".to_owned(),
                "--workspace".to_owned(),
                "--exclude".to_owned(),
                "tofu-db".to_owned(),
            ];
            if !extra_test_args.is_empty() {
                args.push("--".to_owned());
                args.extend(extra_test_args.iter().cloned());
            }
            return Some(args);
        }
        if self.rust_packages.is_empty() && self.rust_targets.is_empty() {
            return None;
        }
        let mut args = Vec::new();
        let needs_authority = self.rust_packages.contains("tofu-server")
            || self.rust_targets.contains_key("tofu-server");
        if needs_authority {
            args.push("--with-server-test-authority".to_owned());
        }

        let mut groups: Vec<Vec<String>> = Vec::new();
        // Feature-isolate `tofu-db` into its own `--then` group when combined
        // with other crates so Cargo never unifies incompatible feature sets.
        let has_tofu_db_pkg = self.rust_packages.contains("tofu-db");
        let has_tofu_db_targets = self.rust_targets.contains_key("tofu-db");
        let other_pkgs: Vec<&String> = self
            .rust_packages
            .iter()
            .filter(|p| p.as_str() != "tofu-db")
            .collect();
        let other_targets: Vec<(&String, &BTreeSet<String>)> = self
            .rust_targets
            .iter()
            .filter(|(p, _)| p.as_str() != "tofu-db" && !self.rust_packages.contains(*p))
            .collect();

        if has_tofu_db_pkg {
            groups.push(vec!["-p".to_owned(), "tofu-db".to_owned()]);
        } else if has_tofu_db_targets {
            let mut g = vec!["-p".to_owned(), "tofu-db".to_owned()];
            for target in &self.rust_targets["tofu-db"] {
                g.push("--test".to_owned());
                g.push(target.clone());
            }
            groups.push(g);
        }

        if !other_pkgs.is_empty() {
            let mut g = Vec::new();
            for pkg in other_pkgs {
                g.push("-p".to_owned());
                g.push(pkg.clone());
            }
            groups.push(g);
        }

        for (pkg, targets) in other_targets {
            let mut g = vec!["-p".to_owned(), pkg.clone()];
            for target in targets {
                g.push("--test".to_owned());
                g.push(target.clone());
            }
            groups.push(g);
        }

        for (idx, group) in groups.into_iter().enumerate() {
            if idx > 0 {
                args.push("--then".to_owned());
            }
            args.extend(group);
        }
        if !extra_test_args.is_empty() {
            args.push("--".to_owned());
            args.extend(extra_test_args.iter().cloned());
        }
        Some(args)
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "changedFiles": self.changed_files,
            "fullWorkspace": self.full_workspace,
            "rustPackages": self.rust_packages,
            "rustTargets": self.rust_targets,
            "xtaskGates": self.xtask_gates,
            "frontendChecks": self.frontend_checks,
            "vitestRelated": self.vitest_related,
            "nodeTests": self.node_tests,
            "shellSyntaxChecks": self.shell_syntax_checks,
            "runTsSdk": self.run_ts_sdk,
            "reasons": self.reasons,
        })
    }
}

pub(crate) fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let (before_dd, test_args) = if let Some(pos) = args.iter().position(|a| a == "--") {
        (&args[..pos], args[pos + 1..].to_vec())
    } else {
        (args, Vec::new())
    };
    let mut opts = CliOptions {
        help: false,
        base: None,
        files: Vec::new(),
        plan_only: false,
        json: false,
        transitive_dependents: false,
        direct_only: false,
        test_args,
    };
    let mut idx = 0usize;
    while idx < before_dd.len() {
        match before_dd[idx].as_str() {
            "-h" | "--help" => opts.help = true,
            "--plan" => opts.plan_only = true,
            "--json" => opts.json = true,
            "--include-dependents" => opts.transitive_dependents = true,
            "--direct-only" => opts.direct_only = true,
            "--base" => {
                idx += 1;
                let value = before_dd
                    .get(idx)
                    .ok_or_else(|| "test-behavior: --base requires a Git revision".to_owned())?;
                opts.base = Some(value.clone());
            }
            "--files" => {
                idx += 1;
                let value = before_dd.get(idx).ok_or_else(|| {
                    "test-behavior: --files requires comma-separated paths".to_owned()
                })?;
                for item in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    opts.files.push(normalize_rel_path(item));
                }
            }
            other => {
                return Err(format!("test-behavior: unknown argument {other:?}"));
            }
        }
        idx += 1;
    }
    Ok(opts)
}

fn normalize_rel_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

fn plan_sources(
    graph: &WorkspaceGraph,
    changed_files: &[String],
    transitive_dependents: bool,
    direct_only: bool,
    checkout: Option<&Path>,
) -> BehaviorPlan {
    // Only direct invocations from Git can disappear. A dependent gate must
    // still run (and fail if missing) even when its test was also deleted.
    let present = |path: &str| {
        !checkout.is_some_and(|root| {
            matches!(root.join(path).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        })
    };
    // Explicit CLI paths are normalized at parsing time. Git paths are literal.
    let mut plan = BehaviorPlan {
        changed_files: changed_files
            .iter()
            .filter(|p| !p.is_empty())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        ..BehaviorPlan::default()
    };
    let mut reasons: BTreeSet<String> = BTreeSet::new();

    for path in &plan.changed_files {
        // 1. Root Cargo manifests/lockfile affect the entire workspace.
        if matches!(
            path.as_str(),
            "Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml"
        ) {
            plan.full_workspace = true;
            plan.xtask_gates.insert("architecture".to_owned());
            reasons.insert(format!("{path} -> full workspace verification"));
            continue;
        }

        // 2. Documentation-only edits never require recompiling Rust or Vite.
        if path.starts_with("docs/") || path.ends_with(".md") {
            plan.xtask_gates.insert("docs-paths".to_owned());
            plan.xtask_gates.insert("package-map".to_owned());
            reasons.insert(format!("{path} -> docs-paths + package-map gates"));
            continue;
        }

        // 3. Machine-readable contracts cross crate & browser boundaries.
        if path.starts_with("contracts/") {
            plan.xtask_gates.insert("contracts".to_owned());
            plan.rust_packages.insert("tofu-contracts".to_owned());
            reasons.insert(format!("{path} -> contracts-check + tofu-contracts"));
            if path.contains("api_v1")
                || path.contains("api_v4")
                || path.contains("api_endpoint_index")
            {
                for t in ["contract_registration", "authz_census", "streaming_census"] {
                    plan.rust_targets
                        .entry("tofu-front-host".to_owned())
                        .or_default()
                        .insert(t.to_owned());
                }
                plan.frontend_checks.insert("check:api-contract".to_owned());
                plan.frontend_checks.insert("typecheck".to_owned());
            }
            if path.contains("events_v1") || path.contains("conversation_sync") {
                plan.rust_packages.insert("tofu-db".to_owned());
                plan.frontend_checks.insert("typecheck".to_owned());
            }
            if path.contains("storage_")
                || path.contains("tofudb_ir")
                || path.contains("native_storage")
            {
                plan.rust_packages.insert("tofu-db".to_owned());
                plan.rust_packages.insert("tofu-sql-authority".to_owned());
                plan.rust_packages.insert("tofu-storage-client".to_owned());
            }
            if path.contains("resource_policy") || path.contains("restart_preparation") {
                plan.rust_packages.insert("tofu-manager".to_owned());
                plan.rust_packages.insert("tofu-sql-authority".to_owned());
            }
            if path.contains("project_") || path.contains("router_") {
                plan.rust_packages.insert("tofu-project".to_owned());
                plan.frontend_checks.insert("typecheck".to_owned());
            }
            continue;
        }

        // 4. First-party Rust workspace crates (target-level precision!).
        if let Some(owner) = graph.owner_of(path) {
            let inside = path
                .strip_prefix(&format!("{}/", owner.rel_dir))
                .unwrap_or("");
            if let Some(stem) = inside
                .strip_prefix("tests/")
                .and_then(|rest| rest.strip_suffix(".rs"))
                .filter(|rest| !rest.contains('/'))
            {
                if owner.test_targets.contains(stem) {
                    plan.rust_targets
                        .entry(owner.name.clone())
                        .or_default()
                        .insert(stem.to_owned());
                    reasons.insert(format!(
                        "{path} -> targeted integration behavior {}::{stem}",
                        owner.name
                    ));
                    continue;
                }
            }

            plan.rust_packages.insert(owner.name.clone());
            if inside.starts_with("tests/") {
                // A shared fixture can affect multiple targets in this crate,
                // but it is not part of the dependency other crates compile.
                reasons.insert(format!("{path} -> integration tests in {}", owner.name));
                continue;
            }
            if inside == "Cargo.toml" {
                plan.xtask_gates.insert("package-map".to_owned());
                plan.xtask_gates.insert("architecture".to_owned());
            }
            if owner.name == "tofu-contracts" {
                plan.xtask_gates.insert("contracts".to_owned());
            }
            if !direct_only {
                let deps = graph.test_dependents_of(
                    &owner.name,
                    transitive_dependents || owner.name == "tofu-contracts",
                );
                if !deps.is_empty() {
                    reasons.insert(format!(
                        "{path} -> {} + dependents ({})",
                        owner.name,
                        deps.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                    plan.rust_packages.extend(deps);
                } else {
                    reasons.insert(format!("{path} -> crate {}", owner.name));
                }
            } else {
                reasons.insert(format!("{path} -> crate {} (direct-only)", owner.name));
            }
            continue;
        }

        // 5. Frontend authoring sources, shell HTML, styles, i18n, and scripts.
        // Runner and dependency changes have no importing source for Vitest
        // to follow. Select the suites themselves.
        if matches!(
            path.as_str(),
            "vitest.config.mjs" | "tsconfig.json" | "package.json" | "package-lock.json"
        ) {
            plan.frontend_checks.insert("test:unit".to_owned());
            if path != "vitest.config.mjs" {
                plan.frontend_checks.insert("typecheck".to_owned());
            }
            if matches!(path.as_str(), "package.json" | "package-lock.json") {
                plan.frontend_checks.insert("check:node-tests".to_owned());
            }
            reasons.insert(format!("{path} -> full frontend unit suite"));
            continue;
        }
        if path.starts_with("frontend/src/")
            || path == "index.html"
            || path.starts_with("static/settings_panels/")
            || path == "vite.config.mjs"
        {
            if path.starts_with("frontend/src/runtime/")
                || path == "index.html"
                || path.starts_with("static/settings_panels/")
            {
                for check in [
                    "check:runtime-compose",
                    "check:lazy-bindings",
                    "check:tdz",
                    "check:reachability",
                    "check:actions",
                    "check:settings-panels",
                ] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.starts_with("frontend/src/styles/") || path == "static/styles.css" {
                for check in [
                    "check:styles-compose",
                    "check:style-tokens",
                    "check:timer-styles",
                ] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.starts_with("frontend/src/i18n/") {
                for check in [
                    "check:i18n-contract",
                    "check:i18n-usage",
                    "check:i18n-dead-keys",
                ] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.starts_with("frontend/src/api/") {
                plan.frontend_checks.insert("check:api-contract".to_owned());
            }
            if path.starts_with("frontend/src/rich-response/") {
                plan.frontend_checks
                    .insert("check:rich-response-contract".to_owned());
            }
            if path.starts_with("frontend/src/")
                && (path.ends_with(".ts") || path.ends_with(".tsx") || path.ends_with(".js"))
            {
                plan.vitest_related.insert(path.clone());
                plan.frontend_checks.insert("typecheck".to_owned());
            }
            if path == "vite.config.mjs" {
                plan.node_tests
                    .insert("tests/vite_asset_publication.test.cjs".to_owned());
            }
            reasons.insert(format!(
                "{path} -> frontend behavioral checks + Vitest related"
            ));
            continue;
        }

        if path == "tests/fixtures/archived_turn_segments.json" {
            plan.rust_packages
                .extend(["tofu-tasks", "tofu-db", "tofu-sql-authority"].map(str::to_owned));
            reasons.insert(format!("{path} -> task and storage archive reconstruction"));
            continue;
        }

        // 6. Targeted Node test files.
        if (path.starts_with("tests/") || path.starts_with("frontend/unit/"))
            && (path.ends_with(".test.cjs") || path.ends_with(".test.mjs"))
        {
            if present(path) {
                plan.node_tests.insert(path.clone());
                reasons.insert(format!("{path} -> node:test {path}"));
            }
            continue;
        }

        // 7. Deployment, restart, and frontend build/check scripts.
        if path.starts_with("scripts/") {
            if path.ends_with(".sh") && present(path) {
                plan.shell_syntax_checks.insert(path.clone());
            }
            if path.contains("deploy_")
                || path.contains("release_")
                || path.contains("manager_")
                || path.contains("build_release_binaries")
            {
                for target in [
                    "deploy_restart_gate",
                    "deferred_restart_gate",
                    "engine_identity_self_measurement",
                    "manager_activation_evidence",
                    "serving_artefact_honesty",
                    "restart_trigger_quiesce",
                ] {
                    plan.rust_targets
                        .entry("tofu-manager".to_owned())
                        .or_default()
                        .insert(target.to_owned());
                }
                reasons.insert(format!(
                    "{path} -> shell syntax + tofu-manager restart/deploy gates"
                ));
                continue;
            }
            if path.contains("runtime") || path.contains("lazy") || path.contains("tdz") {
                for check in [
                    "check:runtime-compose",
                    "check:lazy-bindings",
                    "check:tdz",
                    "check:reachability",
                    "check:actions",
                ] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.contains("i18n") {
                for check in [
                    "check:i18n-contract",
                    "check:i18n-usage",
                    "check:i18n-dead-keys",
                ] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.contains("style") {
                for check in ["check:styles-compose", "check:style-tokens"] {
                    plan.frontend_checks.insert(check.to_owned());
                }
            }
            if path.contains("frontend_api") {
                plan.frontend_checks.insert("check:api-contract".to_owned());
            }
            if path.contains("vite_asset")
                || path.contains("build_frontend")
                || path.contains("canary")
            {
                plan.node_tests
                    .insert("tests/vite_asset_publication.test.cjs".to_owned());
            }
            reasons.insert(format!("{path} -> targeted script behavioral gates"));
            continue;
        }

        // 8. Public TypeScript SDK.
        if path.starts_with("clients/typescript/") {
            plan.run_ts_sdk = true;
            reasons.insert(format!("{path} -> TypeScript SDK tests"));
            continue;
        }

        // 9. Root Makefile or VERSION.
        if path == "Makefile" {
            plan.xtask_gates.insert("architecture".to_owned());
            reasons.insert("Makefile -> architecture gate".to_owned());
        } else if path == "VERSION" {
            plan.rust_packages.insert("tofu-cli".to_owned());
            plan.rust_packages.insert("tofu-front-host".to_owned());
            reasons.insert("VERSION -> tofu-cli + tofu-front-host".to_owned());
        }
    }

    // Deduplicate: any crate already scheduled for full tests doesn't need
    // separate individual `--test` target entries.
    let full_pkgs: Vec<String> = plan.rust_packages.iter().cloned().collect();
    for pkg in full_pkgs {
        plan.rust_targets.remove(&pkg);
    }
    if plan.frontend_checks.contains("test:unit") {
        plan.vitest_related.clear();
    }

    plan.reasons = reasons.into_iter().collect();
    plan
}

pub(crate) fn load_workspace_graph(root: &Path) -> Result<WorkspaceGraph, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(root)
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("test-behavior: failed to run cargo metadata: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "test-behavior: cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_workspace_graph(&output.stdout, root)
}

pub(crate) fn parse_workspace_graph(
    metadata_json: &[u8],
    root: &Path,
) -> Result<WorkspaceGraph, String> {
    let doc: Value = serde_json::from_slice(metadata_json)
        .map_err(|error| format!("test-behavior: invalid cargo metadata JSON: {error}"))?;
    let packages = doc
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "test-behavior: cargo metadata missing packages".to_owned())?;
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut items = Vec::with_capacity(packages.len());
    for pkg in packages {
        let Some(name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest_path) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(dir) = Path::new(manifest_path).parent() else {
            continue;
        };
        let rel_dir = if let Ok(r) = dir.strip_prefix(root) {
            r.to_string_lossy().replace('\\', "/")
        } else if let Ok(r) = dir.strip_prefix(&canon_root) {
            r.to_string_lossy().replace('\\', "/")
        } else if let Ok(canon_dir) = std::fs::canonicalize(dir) {
            canon_dir
                .strip_prefix(&canon_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if rel_dir.is_empty() {
            continue;
        }
        let mut normal_deps = Vec::new();
        let mut dev_deps = Vec::new();
        if let Some(deps) = pkg.get("dependencies").and_then(Value::as_array) {
            for dep in deps {
                let Some(dep_name) = dep.get("name").and_then(Value::as_str) else {
                    continue;
                };
                match dep.get("kind").and_then(Value::as_str) {
                    None | Some("build") => normal_deps.push(dep_name.to_owned()),
                    Some("dev") => dev_deps.push(dep_name.to_owned()),
                    Some(_) => {}
                }
            }
        }
        let mut test_targets = BTreeSet::new();
        if let Some(targets) = pkg.get("targets").and_then(Value::as_array) {
            for target in targets {
                let is_test = target
                    .get("kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("test")));
                if is_test {
                    if let Some(t_name) = target.get("name").and_then(Value::as_str) {
                        test_targets.insert(t_name.to_owned());
                    }
                }
            }
        }
        items.push(WorkspaceCrate {
            name: name.to_owned(),
            rel_dir,
            normal_deps,
            dev_deps,
            test_targets,
        });
    }
    Ok(WorkspaceGraph::from_crates(items))
}

fn detect_changed_files(root: &Path, base: Option<&str>) -> Result<Vec<String>, String> {
    use crate::git_changes::{diff, records};
    let mut files: BTreeSet<_> = diff(root, base.unwrap_or("HEAD"))?.into_iter().collect();
    files.extend(records(
        root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?);
    if base.is_none() && files.is_empty() {
        // A clean checkout uses the last commit, including root and merge commits.
        files.extend(records(
            root,
            &[
                "diff-tree",
                "--root",
                "--diff-merges=first-parent",
                "--no-commit-id",
                "-r",
                "-z",
                "--name-only",
                "--no-renames",
                "HEAD",
                "--",
            ],
        )?);
    }
    Ok(files.into_iter().collect())
}

fn run_subprocess(
    root: &Path,
    label: &str,
    program: &str,
    args: &[String],
) -> Result<(String, bool, f64, String), String> {
    let started = Instant::now();
    let out = Command::new(program)
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("{label}: failed to spawn {program}: {error}"))?;
    let elapsed = started.elapsed().as_secs_f64();
    let ok = out.status.success();
    let mut detail = String::new();
    if !ok {
        if !out.stdout.is_empty() {
            detail.push_str(&String::from_utf8_lossy(&out.stdout));
        }
        if !out.stderr.is_empty() {
            if !detail.is_empty() {
                detail.push('\n');
            }
            detail.push_str(&String::from_utf8_lossy(&out.stderr));
        }
    }
    Ok((label.to_owned(), ok, elapsed, detail))
}

fn run_xtask_gate(root: &Path, gate: &str) -> Result<(String, bool, f64, String), String> {
    let started = Instant::now();
    let res = match gate {
        "docs-paths" => crate::docs_paths::run(root, true, false),
        "package-map" => crate::package_map::run(root, true, false),
        "architecture" => crate::architecture::run(root),
        "contracts" => crate::verify_contracts_check(root),
        other => return Err(format!("unknown xtask gate {other}")),
    };
    let elapsed = started.elapsed().as_secs_f64();
    match res {
        Ok(code) => Ok((
            format!("xtask:{gate}"),
            code == ExitCode::SUCCESS,
            elapsed,
            String::new(),
        )),
        Err(error) => Ok((format!("xtask:{gate}"), false, elapsed, error)),
    }
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let opts = parse_cli_args(args)?;
    if opts.help {
        println!(
            "usage: tofu-xtask test-behavior [--base <ref>] [--files a,b] [--plan] [--json] \
             [--include-dependents|--direct-only] [-- <libtest args...>]\n\
             Computes the exact behavioral verification surface for changed files and executes\n\
             all Rust, contract, docs, and frontend tracks concurrently across available cores."
        );
        return Ok(ExitCode::SUCCESS);
    }

    let graph = load_workspace_graph(root)?;
    let changed = if !opts.files.is_empty() {
        opts.files.clone()
    } else {
        detect_changed_files(root, opts.base.as_deref())?
    };
    let plan = plan_sources(
        &graph,
        &changed,
        opts.transitive_dependents,
        opts.direct_only,
        opts.files.is_empty().then_some(root),
    );

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan.to_json()).unwrap_or_else(|_| "{}".into())
        );
        if opts.plan_only {
            return Ok(ExitCode::SUCCESS);
        }
    } else {
        println!(
            "test-behavior: {} changed file(s) -> full_workspace={}, rust_pkgs={}, rust_targets={}, xtask_gates={}, frontend_checks={}, vitest_related={}, node_tests={}, shell_checks={}",
            plan.changed_files.len(),
            plan.full_workspace,
            plan.rust_packages.len(),
            plan.rust_targets.values().map(BTreeSet::len).sum::<usize>(),
            plan.xtask_gates.len(),
            plan.frontend_checks.len(),
            plan.vitest_related.len(),
            plan.node_tests.len(),
            plan.shell_syntax_checks.len(),
        );
        for reason in &plan.reasons {
            println!("  * {reason}");
        }
        if opts.plan_only {
            return Ok(ExitCode::SUCCESS);
        }
    }

    if plan.is_empty() {
        println!(
            "test-behavior: no affected behavioral verification suites for the detected changes"
        );
        return Ok(ExitCode::SUCCESS);
    }

    let started = Instant::now();
    let rust_args = plan.rust_parallel_args(&opts.test_args);
    let xtask_gates: Vec<String> = plan.xtask_gates.iter().cloned().collect();
    let frontend_checks: Vec<String> = plan.frontend_checks.iter().cloned().collect();
    let vitest_files: Vec<String> = plan.vitest_related.iter().cloned().collect();
    let node_tests: Vec<String> = plan.node_tests.iter().cloned().collect();
    let shell_checks: Vec<String> = plan.shell_syntax_checks.iter().cloned().collect();
    let run_ts_sdk = plan.run_ts_sdk;

    let mut track_results: Vec<(String, bool, f64, String)> = Vec::new();
    std::thread::scope(|scope| -> Result<(), String> {
        let mut handles = Vec::new();

        if let Some(r_args) = rust_args {
            handles.push(scope.spawn(move || {
                let t0 = Instant::now();
                let res = crate::test_parallel::run(&r_args, root);
                let dt = t0.elapsed().as_secs_f64();
                match res {
                    Ok(code) => Ok((
                        "rust:test-parallel".to_owned(),
                        code == ExitCode::SUCCESS,
                        dt,
                        String::new(),
                    )),
                    Err(error) => Ok(("rust:test-parallel".to_owned(), false, dt, error)),
                }
            }));
        }

        for gate in xtask_gates {
            handles.push(scope.spawn(move || run_xtask_gate(root, &gate)));
        }

        if !frontend_checks.is_empty() {
            let only = frontend_checks.join(",");
            handles.push(scope.spawn(move || {
                run_subprocess(
                    root,
                    "frontend:checks",
                    "node",
                    &[
                        "scripts/check_frontend_parallel.mjs".to_owned(),
                        "--mode".to_owned(),
                        "fast".to_owned(),
                        "--only".to_owned(),
                        only,
                    ],
                )
            }));
        }

        if !vitest_files.is_empty() {
            let vitest_bin = root.join("node_modules/.bin/vitest");
            let mut v_args = vec![
                "related".to_owned(),
                "--run".to_owned(),
                "--passWithNoTests".to_owned(),
            ];
            v_args.extend(vitest_files);
            let prog = vitest_bin.to_string_lossy().into_owned();
            handles
                .push(scope.spawn(move || {
                    run_subprocess(root, "frontend:vitest-related", &prog, &v_args)
                }));
        }

        if !node_tests.is_empty() {
            handles.push(scope.spawn(move || {
                // Node can succeed when one of several explicit patterns is absent.
                for path in &node_tests {
                    if !root.join(path).is_file() {
                        return Err(format!(
                            "frontend:node-tests: required test missing: {path}"
                        ));
                    }
                }
                // The CLI expands globs even for existing paths. The test API
                // accepts literal files. Do not inherit --eval in test children.
                const RUN_FILES: &str = r#"
                    process.execArgv.length = 0;
                    const { run } = require('node:test');
                    const { tap } = require('node:test/reporters');
                    const tests = run({ files: process.argv.slice(1), concurrency: true });
                    tests.on('test:fail', () => { process.exitCode = 1; });
                    tests.compose(tap).pipe(process.stdout);
                "#;
                let mut args = vec!["--eval".to_owned(), RUN_FILES.to_owned(), "--".to_owned()];
                args.extend(node_tests);
                run_subprocess(root, "frontend:node-tests", "node", &args)
            }));
        }

        if !shell_checks.is_empty() {
            handles.push(scope.spawn(move || {
                let t0 = Instant::now();
                for script in &shell_checks {
                    let (_, ok, _, detail) = run_subprocess(
                        root,
                        &format!("bash -n {script}"),
                        "bash",
                        &["-n".to_owned(), script.clone()],
                    )?;
                    if !ok {
                        return Ok((
                            format!("shell:syntax ({script})"),
                            false,
                            t0.elapsed().as_secs_f64(),
                            detail,
                        ));
                    }
                }
                Ok((
                    format!("shell:syntax ({})", shell_checks.len()),
                    true,
                    t0.elapsed().as_secs_f64(),
                    String::new(),
                ))
            }));
        }

        if run_ts_sdk {
            handles.push(scope.spawn(move || {
                run_subprocess(
                    root,
                    "sdk:typescript",
                    "npm",
                    &[
                        "--prefix".to_owned(),
                        "clients/typescript".to_owned(),
                        "test".to_owned(),
                    ],
                )
            }));
        }

        for handle in handles {
            let outcome = handle
                .join()
                .unwrap_or_else(|_| Err("test-behavior worker thread panicked".to_owned()))?;
            track_results.push(outcome);
        }
        Ok(())
    })?;

    let mut failed = 0usize;
    for (label, ok, elapsed, detail) in &track_results {
        let tag = if *ok { "ok  " } else { "FAIL" };
        println!("  [{tag}] {label:<36} ({elapsed:.2}s)");
        if !ok {
            failed += 1;
            if !detail.is_empty() {
                eprintln!("\n=== FAILED {label} ===\n{detail}");
            }
        }
    }
    println!(
        "test-behavior: {} passed, {} failed across {} track(s) in {:.2}s",
        track_results.len() - failed,
        failed,
        track_results.len(),
        started.elapsed().as_secs_f64()
    );
    if failed == 0 {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_behavior(
        graph: &WorkspaceGraph,
        files: &[String],
        transitive: bool,
        direct: bool,
    ) -> BehaviorPlan {
        plan_sources(graph, files, transitive, direct, None)
    }

    fn sample_graph() -> WorkspaceGraph {
        WorkspaceGraph::from_crates(vec![
            WorkspaceCrate {
                name: "tofu-contracts".into(),
                rel_dir: "packages/tofu-contracts".into(),
                normal_deps: vec![],
                dev_deps: vec![],
                test_targets: BTreeSet::from(["api_contract".into()]),
            },
            WorkspaceCrate {
                name: "tofu-manager".into(),
                rel_dir: "packages/tofu-manager".into(),
                normal_deps: vec![],
                dev_deps: vec![],
                test_targets: BTreeSet::from(["deploy_restart_gate".into()]),
            },
            WorkspaceCrate {
                name: "tofu-cli".into(),
                rel_dir: "packages/tofu-cli".into(),
                normal_deps: vec!["tofu-manager".into()],
                dev_deps: vec![],
                test_targets: BTreeSet::from(["integration".into()]),
            },
            WorkspaceCrate {
                name: "tofu-db".into(),
                rel_dir: "packages/tofu-db".into(),
                normal_deps: vec!["tofu-contracts".into()],
                dev_deps: vec![],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-server".into(),
                rel_dir: "packages/tofu-server".into(),
                normal_deps: vec!["tofu-contracts".into(), "tofu-cli".into()],
                dev_deps: vec!["tofu-db".into(), "tofu-sql-authority".into()],
                test_targets: BTreeSet::from(["storage_backed_route".into()]),
            },
        ])
    }

    #[test]
    fn parses_cli_flags_and_passthrough_args() {
        let args: Vec<String> = vec![
            "--base",
            "main",
            "--files",
            "docs/README.md, packages/tofu-manager/src/lib.rs",
            "--plan",
            "--json",
            "--include-dependents",
            "--",
            "--nocapture",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_cli_args(&args).unwrap();
        assert_eq!(parsed.base.as_deref(), Some("main"));
        assert_eq!(
            parsed.files,
            vec!["docs/README.md", "packages/tofu-manager/src/lib.rs"]
        );
        assert!(parsed.plan_only);
        assert!(parsed.json);
        assert!(parsed.transitive_dependents);
        assert_eq!(parsed.test_args, vec!["--nocapture"]);
        assert_eq!(
            parse_cli_args(&["--unknown".into()]).unwrap_err(),
            "test-behavior: unknown argument \"--unknown\""
        );
    }

    #[test]
    fn docs_only_change_skips_rust_and_frontend_builds() {
        let graph = sample_graph();
        let plan = plan_behavior(&graph, &["docs/RUST_BUILDS.md".into()], false, false);
        assert!(!plan.full_workspace);
        assert!(plan.rust_packages.is_empty());
        assert!(plan.rust_targets.is_empty());
        assert!(plan.frontend_checks.is_empty());
        assert!(plan.xtask_gates.contains("docs-paths"));
        assert!(plan.xtask_gates.contains("package-map"));
        assert!(plan.rust_parallel_args(&[]).is_none());
    }

    #[test]
    fn integration_test_only_edit_selects_single_target() {
        let graph = sample_graph();
        let plan = plan_behavior(
            &graph,
            &["packages/tofu-manager/tests/deploy_restart_gate.rs".into()],
            false,
            false,
        );
        assert!(plan.rust_packages.is_empty());
        assert_eq!(
            plan.rust_targets.get("tofu-manager"),
            Some(&BTreeSet::from(["deploy_restart_gate".into()]))
        );
        assert_eq!(
            plan.rust_parallel_args(&[]),
            Some(vec![
                "-p".into(),
                "tofu-manager".into(),
                "--test".into(),
                "deploy_restart_gate".into(),
            ])
        );
    }

    #[test]
    fn crate_src_edit_selects_owner_and_dependents() {
        let graph = sample_graph();
        let direct = plan_behavior(
            &graph,
            &["packages/tofu-manager/src/runtime_binaries.rs".into()],
            false,
            false,
        );
        assert!(direct.rust_packages.contains("tofu-manager"));
        assert!(direct.rust_packages.contains("tofu-cli"));
        assert!(!direct.rust_packages.contains("tofu-server"));

        let transitive = plan_behavior(
            &graph,
            &["packages/tofu-manager/src/runtime_binaries.rs".into()],
            true,
            false,
        );
        assert!(transitive.rust_packages.contains("tofu-server"));

        let direct_only = plan_behavior(
            &graph,
            &["packages/tofu-manager/src/runtime_binaries.rs".into()],
            false,
            true,
        );
        assert_eq!(
            direct_only.rust_packages,
            BTreeSet::from(["tofu-manager".into()])
        );
    }

    #[test]
    fn contract_and_root_manifest_rules_select_cross_boundary_suites() {
        let graph = sample_graph();
        let api_plan = plan_behavior(
            &graph,
            &["contracts/api_v1_paths/project.yaml".into()],
            false,
            false,
        );
        assert!(api_plan.xtask_gates.contains("contracts"));
        assert!(api_plan.rust_packages.contains("tofu-contracts"));
        assert!(api_plan.frontend_checks.contains("check:api-contract"));
        assert!(api_plan
            .rust_targets
            .get("tofu-front-host")
            .is_some_and(|t| t.contains("authz_census")));

        let storage_plan = plan_behavior(
            &graph,
            &["contracts/tofudb_ir_v1.json".into()],
            false,
            false,
        );
        assert!(storage_plan.rust_packages.contains("tofu-db"));
        assert!(storage_plan.rust_packages.contains("tofu-sql-authority"));
        let args = storage_plan.rust_parallel_args(&[]).unwrap();
        assert!(args.contains(&"--then".to_owned()));

        let root_plan = plan_behavior(&graph, &["Cargo.toml".into()], false, false);
        assert!(root_plan.full_workspace);
        assert!(root_plan
            .rust_parallel_args(&[])
            .unwrap()
            .contains(&"--workspace".to_owned()));
    }

    #[test]
    fn frontend_and_deploy_script_changes_select_matching_behavioral_tracks() {
        let graph = sample_graph();
        let fe_plan = plan_behavior(
            &graph,
            &[
                "frontend/src/runtime/sections/chat.js".into(),
                "frontend/src/i18n/en.json".into(),
                "scripts/deploy_local.sh".into(),
                "tests/vite_asset_publication.test.cjs".into(),
                "clients/typescript/src/index.ts".into(),
            ],
            false,
            false,
        );
        assert!(fe_plan.frontend_checks.contains("check:lazy-bindings"));
        assert!(fe_plan.frontend_checks.contains("check:i18n-usage"));
        assert!(fe_plan
            .vitest_related
            .contains("frontend/src/runtime/sections/chat.js"));
        assert!(fe_plan
            .shell_syntax_checks
            .contains("scripts/deploy_local.sh"));
        assert!(fe_plan
            .rust_targets
            .get("tofu-manager")
            .is_some_and(|t| t.contains("deploy_restart_gate")));
        assert!(fe_plan
            .node_tests
            .contains("tests/vite_asset_publication.test.cjs"));
        assert!(fe_plan.run_ts_sdk);
        assert!(!fe_plan.is_empty());
        assert_eq!(fe_plan.to_json()["runTsSdk"], json!(true));
    }

    #[test]
    fn behavior_selects_dev_dependents_only_at_the_end_of_a_build_path() {
        let package = |name: &str, dependencies: Value| {
            json!({
                "name": name, "manifest_path": format!("/repo/packages/{name}/Cargo.toml"),
                "dependencies": dependencies, "targets": []
            })
        };
        let metadata = json!({"packages":[
            package("tofu-db", json!([])),
            package("tofu-server", json!([{"name":"tofu-db","kind":"dev"}])),
            package("tofu-engine-e2e", json!([{"name":"tofu-server","kind":"dev"}])),
            package("client", json!([{"name":"tofu-server","kind":null}])),
            package("adapter", json!([{"name":"tofu-db","kind":"build"}])),
            package("wrapper", json!([{"name":"adapter","kind":null}])),
            package("integration", json!([{"name":"wrapper","kind":"dev"}])),
        ]});
        let graph =
            parse_workspace_graph(&serde_json::to_vec(&metadata).unwrap(), Path::new("/repo"))
                .unwrap();
        let changed = ["packages/tofu-db/src/lib.rs".to_owned()];
        let direct = plan_behavior(&graph, &changed, false, false);
        assert_eq!(
            direct.rust_packages,
            BTreeSet::from(["tofu-db".into(), "adapter".into(), "tofu-server".into()])
        );
        let args = direct.rust_parallel_args(&[]).unwrap();
        assert_eq!(args[0], "--with-server-test-authority");
        assert_eq!(args[1..4], ["-p", "tofu-db", "--then"]);
        let expanded = plan_behavior(&graph, &changed, true, false);
        assert_eq!(
            expanded.rust_packages,
            BTreeSet::from([
                "tofu-db".into(),
                "tofu-server".into(),
                "adapter".into(),
                "wrapper".into(),
                "integration".into()
            ])
        );
        assert_eq!(
            plan_behavior(&graph, &changed, true, true).rust_packages,
            BTreeSet::from(["tofu-db".into()])
        );
        assert_eq!(
            graph.dependents_of("tofu-db", true),
            BTreeSet::from(["adapter".into(), "wrapper".into()])
        );
    }

    #[test]
    fn workspace_test_consumers_are_selected_for_source_but_not_fixture_changes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let graph = load_workspace_graph(root).unwrap();
        for owner in ["tofu-db", "tofu-sql-authority", "tofu-server"] {
            let changed = [format!("packages/{owner}/src/lib.rs")];
            let plan = plan_behavior(&graph, &changed, false, false);
            assert!(plan.rust_packages.contains("tofu-engine-e2e"), "{owner}");
            assert!(plan.rust_packages.contains("tofu-server"), "{owner}");
        }
        let contracts = plan_behavior(
            &graph,
            &["packages/tofu-contracts/src/lib.rs".into()],
            false,
            false,
        );
        assert!(contracts.rust_packages.contains("tofu-api-contracts"));
        let fixture = plan_behavior(
            &graph,
            &["packages/tofu-server/tests/support/mod.rs".into()],
            true,
            false,
        );
        assert_eq!(
            fixture.rust_packages,
            BTreeSet::from(["tofu-server".into()])
        );
    }

    #[test]
    fn parses_workspace_graph_from_cargo_metadata_json() {
        let json = br#"{
            "packages": [
                {
                    "name": "tofu-a",
                    "manifest_path": "/repo/packages/tofu-a/Cargo.toml",
                    "dependencies": [{"name": "tofu-b", "kind": null}],
                    "targets": [{"name": "it_smoke", "kind": ["test"]}]
                },
                {
                    "name": "tofu-b",
                    "manifest_path": "/repo/packages/tofu-b/Cargo.toml",
                    "dependencies": [],
                    "targets": [{"name": "tofu_b", "kind": ["lib"]}]
                }
            ]
        }"#;
        let graph = parse_workspace_graph(json, Path::new("/repo")).unwrap();
        assert_eq!(graph.crates.len(), 2);
        assert_eq!(
            graph
                .owner_of("packages/tofu-a/tests/it_smoke.rs")
                .map(|c| c.name.as_str()),
            Some("tofu-a")
        );
        assert!(graph.dependents_of("tofu-b", false).contains("tofu-a"));
        let bad_json_err = parse_workspace_graph(b"not json", Path::new("/repo")).unwrap_err();
        assert!(
            bad_json_err.starts_with("test-behavior: invalid cargo metadata JSON:"),
            "unexpected error: {bad_json_err}"
        );
        assert_eq!(
            parse_workspace_graph(b"{}", Path::new("/repo")).unwrap_err(),
            "test-behavior: cargo metadata missing packages"
        );
    }

    #[test]
    fn plans_scripts_makefile_version_and_deduplicates_targets() {
        let graph = sample_graph();
        let plan = plan_behavior(
            &graph,
            &[
                "scripts/runtime_action_analysis.mjs".into(),
                "scripts/check_i18n_usage.mjs".into(),
                "scripts/compose_frontend_styles.mjs".into(),
                "scripts/frontend_api_inventory.mjs".into(),
                "scripts/build_frontend.mjs".into(),
                "Makefile".into(),
                "VERSION".into(),
                "packages/tofu-manager/tests/deploy_restart_gate.rs".into(),
                "packages/tofu-manager/src/lib.rs".into(),
                "frontend/src/styles/app.css".into(),
                "frontend/src/api/client.ts".into(),
                "frontend/src/rich-response/render.ts".into(),
                "static/settings_panels/general.html".into(),
                "vite.config.mjs".into(),
            ],
            false,
            false,
        );
        assert!(plan.frontend_checks.contains("check:runtime-compose"));
        assert!(plan.frontend_checks.contains("check:i18n-contract"));
        assert!(plan.frontend_checks.contains("check:styles-compose"));
        assert!(plan.frontend_checks.contains("check:api-contract"));
        assert!(plan.frontend_checks.contains("check:settings-panels"));
        assert!(plan
            .frontend_checks
            .contains("check:rich-response-contract"));
        assert!(plan.frontend_checks.contains("typecheck"));
        assert!(plan.vitest_related.contains("frontend/src/api/client.ts"));
        assert!(plan
            .node_tests
            .contains("tests/vite_asset_publication.test.cjs"));
        assert!(plan.xtask_gates.contains("architecture"));
        assert!(plan.rust_packages.contains("tofu-cli"));
        assert!(plan.rust_packages.contains("tofu-front-host"));
        assert!(plan.rust_packages.contains("tofu-manager"));
        assert!(
            !plan.rust_targets.contains_key("tofu-manager"),
            "full crate test must deduplicate per-target entries"
        );
        let args = plan
            .rust_parallel_args(&["--nocapture".into()])
            .expect("rust args");
        assert!(args.ends_with(&["--".into(), "--nocapture".into()]));

        // Explicit CLI flag edge cases.
        assert!(parse_cli_args(&["--help".into()]).unwrap().help);
        assert!(
            parse_cli_args(&["--direct-only".into()])
                .unwrap()
                .direct_only
        );
        assert_eq!(
            parse_cli_args(&["--base".into()]).unwrap_err(),
            "test-behavior: --base requires a Git revision"
        );
        assert_eq!(
            parse_cli_args(&["--files".into()]).unwrap_err(),
            "test-behavior: --files requires comma-separated paths"
        );
    }

    #[test]
    fn frontend_configuration_checks_the_whole_affected_suite_once() {
        for path in [
            "vitest.config.mjs",
            "tsconfig.json",
            "package.json",
            "package-lock.json",
        ] {
            let plan = plan_behavior(&sample_graph(), &[path.into()], false, false);
            assert!(plan.frontend_checks.contains("test:unit"), "{path}");
            if path != "vitest.config.mjs" {
                assert!(plan.frontend_checks.contains("typecheck"), "{path}");
            }
            if path.starts_with("package") {
                assert!(plan.frontend_checks.contains("check:node-tests"), "{path}");
            }
        }
        let files = [
            "vitest.config.mjs".to_owned(),
            "frontend/src/api/client.ts".to_owned(),
        ];
        let plan = plan_behavior(&sample_graph(), &files, false, false);
        assert!(plan.frontend_checks.contains("test:unit"));
        assert!(plan.frontend_checks.contains("check:api-contract"));
        assert!(plan.vitest_related.is_empty());
    }

    #[test]
    fn changing_archived_round_fixtures_selects_all_three_assemblers() {
        let files = ["tests/fixtures/archived_turn_segments.json".to_owned()];
        let plan = plan_behavior(&sample_graph(), &files, false, true);
        assert_eq!(
            plan.rust_packages,
            BTreeSet::from([
                "tofu-tasks".into(),
                "tofu-db".into(),
                "tofu-sql-authority".into()
            ])
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_dangling_script_link_is_a_broken_check_not_a_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = "scripts/check.sh";
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join(path)).unwrap();
        let plan = plan_sources(
            &sample_graph(),
            &[path.into()],
            false,
            false,
            Some(dir.path()),
        );
        assert!(plan.shell_syntax_checks.contains(path));
    }

    #[test]
    fn moves_keep_dependent_gates_but_only_invoke_surviving_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("scripts/new.sh"), "true").unwrap();
        std::fs::write(root.join("tests/new.test.cjs"), "").unwrap();
        let files = [
            "scripts/deploy_old.sh".into(),
            "scripts/new.sh".into(),
            "tests/old.test.cjs".into(),
            "tests/new.test.cjs".into(),
            "tests/vite_asset_publication.test.cjs".into(),
            "vite.config.mjs".into(),
        ];
        let plan = plan_sources(&sample_graph(), &files, false, false, Some(root));
        assert_eq!(
            plan.shell_syntax_checks,
            BTreeSet::from(["scripts/new.sh".into()])
        );
        assert_eq!(
            plan.node_tests,
            BTreeSet::from([
                "tests/new.test.cjs".into(),
                "tests/vite_asset_publication.test.cjs".into(),
            ])
        );
        assert!(plan.rust_targets["tofu-manager"].contains("deploy_restart_gate"));
    }

    #[test]
    fn detects_changed_files_across_committed_dirty_and_base_refs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("a.txt"), "v1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "c1"]);
        assert_eq!(detect_changed_files(root, None).unwrap(), vec!["a.txt"]);
        std::fs::write(root.join("b.txt"), "v1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "c2"]);

        // Clean working tree falls back to HEAD~1..HEAD.
        assert_eq!(detect_changed_files(root, None).unwrap(), vec!["b.txt"]);

        // Dirty + untracked working tree overrides fallback.
        std::fs::write(root.join("a.txt"), "v2\n").unwrap();
        std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
        let dirty = detect_changed_files(root, None).unwrap();
        assert_eq!(dirty, vec!["a.txt", "new.txt"]);

        // Explicit --base includes committed delta since HEAD~1 plus dirty + untracked.
        let from_base = detect_changed_files(root, Some("HEAD~1")).unwrap();
        assert_eq!(from_base, vec!["a.txt", "b.txt", "new.txt"]);

        git(&["config", "core.quotePath", "true"]);
        git(&["config", "diff.renames", "true"]);
        std::fs::create_dir_all(root.join("packages/tofu-cli/src")).unwrap();
        std::fs::create_dir_all(root.join("packages/tofu-manager/src")).unwrap();
        let old = "packages/tofu-cli/src/原 文件.rs";
        let new = "packages/tofu-manager/src/新 文件.rs";
        let fresh = "frontend/src/中文.test.ts";
        std::fs::write(root.join(old), "fn run() {}").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "source"]);
        git(&["mv", old, new]);
        std::fs::create_dir_all(root.join("frontend/src")).unwrap();
        std::fs::write(root.join(fresh), "").unwrap();
        let paths = detect_changed_files(root, None).unwrap();
        assert_eq!(paths, [fresh, old, new]);
        let plan = plan_behavior(&sample_graph(), &paths, false, true);
        assert!(plan.vitest_related.contains(fresh));
        assert!(plan.rust_packages.contains("tofu-cli"));
        assert!(plan.rust_packages.contains("tofu-manager"));
        assert!(detect_changed_files(root, Some("missing-ref")).is_err());
    }

    #[test]
    fn executes_plan_help_empty_subprocess_and_in_process_gates() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        assert_eq!(run(&["--help".into()], root).unwrap(), ExitCode::SUCCESS);
        assert_eq!(
            run(
                &[
                    "--plan".into(),
                    "--json".into(),
                    "--files".into(),
                    "Makefile,VERSION".into(),
                ],
                root,
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &[
                    "--plan".into(),
                    "--files".into(),
                    "UNTRACKED_NOOP.txt".into()
                ],
                root,
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(&["--files".into(), "UNTRACKED_NOOP.txt".into()], root).unwrap(),
            ExitCode::SUCCESS
        );
        // End-to-end execution of an in-process xtask gate (`architecture`).
        assert_eq!(
            run(&["--files".into(), "Makefile".into()], root).unwrap(),
            ExitCode::SUCCESS
        );

        let (label, ok, _, detail) =
            run_subprocess(root, "ok-cmd", "sh", &["-c".into(), "echo hello".into()]).unwrap();
        assert_eq!(label, "ok-cmd");
        assert!(ok);
        assert!(detail.is_empty());

        let (_, fail_ok, _, fail_detail) = run_subprocess(
            root,
            "fail-cmd",
            "sh",
            &["-c".into(), "echo out; echo err >&2; exit 3".into()],
        )
        .unwrap();
        assert!(!fail_ok);
        assert!(fail_detail.contains("out"));
        assert!(fail_detail.contains("err"));

        assert_eq!(
            run_xtask_gate(root, "unknown-gate").unwrap_err(),
            "unknown xtask gate unknown-gate"
        );
        let (_, pkg_ok, _, _) = run_xtask_gate(root, "package-map").unwrap();
        assert!(pkg_ok);
        let (_, contracts_ok, _, _) = run_xtask_gate(root, "contracts").unwrap();
        assert!(contracts_ok);
    }
}
