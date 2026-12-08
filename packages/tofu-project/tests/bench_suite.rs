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
