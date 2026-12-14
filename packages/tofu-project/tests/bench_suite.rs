//! Pure-Rust reproducible benchmark probe for `tofu-project`:
//! 1. `IntegrationRadar` cross-lane path-overlap detection throughput (10,000 touches).
//! 2. `O(log N)` Green Spine deterministic regression bisection over 16 git commits.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tofu_project::green_spine::{bisect_first_bad_commit, IntegrationRadar};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Tofu Bench")
        .env("GIT_AUTHOR_EMAIL", "bench@tofu.local")
        .env("GIT_COMMITTER_NAME", "Tofu Bench")
        .env("GIT_COMMITTER_EMAIL", "bench@tofu.local")
        .output()
        .expect("git must run");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn bench_integration_radar_and_green_spine_bisect() {
    // 1. IntegrationRadar throughput across 10,000 cross-lane touches.
    let radar = IntegrationRadar::default();
    let n_touches = 10_000usize;
    let mut overlaps = 0usize;
    let t_radar = Instant::now();
    for i in 0..n_touches {
        let lane = format!("worker-{}", i % 8);
        let path = format!("src/module_{}.rs", i % 61);
        if radar.record_touch("repo-bench", &lane, &path).is_some() {
            overlaps += 1;
        }
    }
    let radar_ms = t_radar.elapsed().as_secs_f64() * 1_000.0;
    assert!(overlaps > 0);

    // 2. Real Git 16-commit O(log N) Green Spine bisect.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let repo = std::env::temp_dir().join(format!("tofu-gs-bench-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&repo);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    let mut shas = Vec::new();
    for i in 0..16usize {
        fs::write(
            repo.join("state.txt"),
            if i < 11 {
                format!("ok-{i}\n")
            } else {
                format!("BROKEN-{i}\n")
            },
        )
        .unwrap();
        git(&repo, &["add", "state.txt"]);
        git(&repo, &["commit", "-m", &format!("commit {i}")]);
        shas.push(git(&repo, &["rev-parse", "HEAD"]));
    }

    let t_bisect = Instant::now();
    let outcome = bisect_first_bad_commit(&shas[1..], |sha| {
        let out = git(&repo, &["show", &format!("{sha}:state.txt")]);
        !out.starts_with("BROKEN")
    });
    let bisect_ms = t_bisect.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(outcome.culprit_commit.as_deref(), Some(shas[11].as_str()));
    assert!(
        outcome.probes_executed <= 5,
        "expected O(log2 16) <= 5 probes, got {}",
        outcome.probes_executed
    );

    let report = json!({
        "suite": "tofu-project",
        "bench": "integration_radar_and_green_spine_bisect",
        "radar_touches": n_touches,
        "radar_ms": (radar_ms * 100.0).round() / 100.0,
        "radar_overlaps": overlaps,
        "bisect_commits": 16,
        "bisect_probes": outcome.probes_executed,
        "bisect_ms": (bisect_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn bench_fuse_walk_and_plan_content() {
    use std::collections::HashSet;
    use tofu_project::managed_repo_core::plan_content;
    use tofu_project::read_tools_core::fallback_find;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!("tofu-walk-bench-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let mut untracked = Vec::with_capacity(500);
    // 500 source files under src/
    for m in 0..25usize {
        let dir = root.join(format!("src/mod_{m:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..20usize {
            let rel = format!("src/mod_{m:02}/file_{f:02}.rs");
            fs::write(
                root.join(&rel),
                format!("pub fn f_{m}_{f}() -> usize {{ {f} }}\n"),
            )
            .unwrap();
            untracked.push(rel);
        }
    }
    // 1,500 ignored files under node_modules/
    for p in 0..30usize {
        let dir = root.join(format!("node_modules/pkg_{p:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..50usize {
            fs::write(
                dir.join(format!("chunk_{f:02}.js")),
                "module.exports = {};\n",
            )
            .unwrap();
        }
    }
    // 1,000 ignored files under target/
    for p in 0..20usize {
        let dir = root.join(format!("target/debug/dep_{p:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..50usize {
            fs::write(dir.join(format!("obj_{f:02}.o")), "artifact").unwrap();
        }
    }

    let root_str = root.to_str().unwrap();
    let ignore_dirs = vec!["node_modules".to_owned(), "target".to_owned()];
    let t_find = Instant::now();
    let found = fallback_find(
        root_str,
        root_str,
        "*.rs",
        10_000,
        true,
        true,
        false,
        30.0,
        &ignore_dirs,
        &[],
    )
    .unwrap();
    let find_ms = t_find.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(found.len(), 500);

    let manifests: HashSet<String> = ["Cargo.toml", "package.json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let t_plan = Instant::now();
    let plan = plan_content(
        root_str,
        &untracked,
        &[],
        10 * 1024 * 1024,
        1000,
        None,
        &manifests,
    );
    let plan_ms = t_plan.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(plan["versioned"].as_array().unwrap().len(), 500);

    let report = json!({
        "suite": "tofu-project",
        "bench": "fuse_walk_and_plan_content",
        "total_tree_files": 3000,
        "matched_files": found.len(),
        "fallback_find_ms": (find_ms * 100.0).round() / 100.0,
        "plan_content_ms": (plan_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bench_git_landing_and_lanes_ops() {
    use base64::Engine as _;
    use serde_json::{Map, Value};
    use std::collections::HashMap;
    use tofu_project::git_landing_engine::{bl_sanity_check_tree_rust, cl_generated_tree_rust};
    use tofu_project::landing_verification::lv_check_revision_prep_rust;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let repo =
        std::env::temp_dir().join(format!("tofu-gitops-bench-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&repo);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "# Bench repo\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "initial"]);
    let base_sha = git(&repo, &["rev-parse", "HEAD"]);

    // Commit 20 32-KB blobs (JSON + Rust + Python) on a feature branch for sanity-check bench.
    git(&repo, &["checkout", "-b", "feature/bench"]);
    fs::create_dir_all(repo.join("src")).unwrap();
    for i in 0..20usize {
        if i % 3 == 0 {
            let mut entries = Map::new();
            for j in 0..400usize {
                entries.insert(
                    format!("k_{i}_{j}"),
                    json!(format!("value_payload_{j:04}_abcdef")),
                );
            }
            fs::write(
                repo.join(format!("src/data_{i:02}.json")),
                Value::Object(entries).to_string(),
            )
            .unwrap();
        } else if i % 3 == 1 {
            let body = format!("def fn_{i}(x):\n    return x + {i}\n").repeat(800);
            fs::write(repo.join(format!("src/mod_{i:02}.py")), body).unwrap();
        } else {
            let body = format!("pub fn rust_fn_{i}(x: u64) -> u64 {{ x + {i} }}\n").repeat(700);
            fs::write(repo.join(format!("src/mod_{i:02}.rs")), body).unwrap();
        }
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "add 20 blobs"]);
    let head_sha = git(&repo, &["rev-parse", "HEAD"]);
    let head_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let env: HashMap<String, String> = std::env::vars().collect();
    let repo_str = repo.to_str().unwrap();

    // 1. lv_check_revision_prep_rust (5 runs).
    let t_lv = Instant::now();
    for _ in 0..5 {
        let prep = lv_check_revision_prep_rust(repo_str, &base_sha, Some(&head_sha), &env).unwrap();
        assert_eq!(prep["head"].as_str(), Some(head_sha.as_str()));
    }
    let lv_ms = t_lv.elapsed().as_secs_f64() * 1_000.0;

    // 2. cl_generated_tree_rust (30 files).
    let mut outputs_b64 = Map::new();
    let payload_4kb = "generated_contract_line = 1234567890;\n".repeat(100);
    let b64_4kb = base64::engine::general_purpose::STANDARD.encode(payload_4kb.as_bytes());
    for i in 0..30usize {
        outputs_b64.insert(
            format!("gen/file_{i:02}.rs"),
            Value::String(b64_4kb.clone()),
        );
    }
    let old_modes = HashMap::new();
    let t_gen = Instant::now();
    let gen_tree =
        cl_generated_tree_rust(repo_str, &head_tree, &outputs_b64, &old_modes, &env).unwrap();
    let gen_ms = t_gen.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(gen_tree.len(), 40);

    // 3. bl_sanity_check_tree_rust (20 blobs).
    let t_sanity = Instant::now();
    let sanity = bl_sanity_check_tree_rust(repo_str, &base_sha, &head_tree, &env).unwrap();
    let sanity_ms = t_sanity.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(sanity["status"], "ok");

    let report = json!({
        "suite": "tofu-project",
        "bench": "git_landing_and_lanes_ops",
        "lv_prep_5x_ms": (lv_ms * 100.0).round() / 100.0,
        "cl_generated_tree_30f_ms": (gen_ms * 100.0).round() / 100.0,
        "bl_sanity_check_20b_ms": (sanity_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
    let _ = fs::remove_dir_all(&repo);
}
