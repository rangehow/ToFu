//! End-to-end smoke test executing the compiled `harness_db_bench` binary in `--quick`
//! mode across all 6 benchmarks (including a real OS `SIGKILL` child-process trial)
//! and verifying both `results.json` and `RESULTS.md` outputs.

use std::fs;
use std::process::Command;

use harness_db_bench::benches::BenchmarkSuiteReport;

#[test]
fn quick_end_to_end_suite_passes_all_six_benchmarks_and_sigkill_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let json_path = tmp.path().join("results.json");
    let md_path = tmp.path().join("RESULTS.md");

    let bin = env!("CARGO_BIN_EXE_harness_db_bench");
    let output = Command::new(bin)
        .arg("--quick")
        .arg("--output")
        .arg(&json_path)
        .arg("--markdown")
        .arg(&md_path)
        .output()
        .expect("failed to execute harness_db_bench binary");

    assert!(
        output.status.success(),
        "harness_db_bench --quick failed:\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json_raw = fs::read_to_string(&json_path).unwrap();
    let report: BenchmarkSuiteReport = serde_json::from_str(&json_raw).unwrap();

    // Benchmark 1 invariants.
    assert_eq!(report.benchmark_1_context_continuation.rows.len(), 2);
    for row in &report.benchmark_1_context_continuation.rows {
        assert_eq!(row.tofu_steps_scanned, 2);
        assert_eq!(row.sqlite_steps_scanned, (row.history_steps + 2) as u64);
        assert_eq!(row.jsonl_steps_scanned, (row.history_steps + 2) as u64);
    }

    // Benchmark 2 invariants.
    assert!(report.benchmark_2_parallel_branching.tofu_diff_subtrees_skipped_avg > 0.0);

    // Benchmark 3 invariants.
    assert!(report.benchmark_3_hybrid_memory.tofu_branch_isolation_verified);
    assert!(report.benchmark_3_hybrid_memory.tofu_vector_recall_at_10 >= 0.8);

    // Benchmark 4 real SIGKILL invariants.
    let b4 = &report.benchmark_4_sigkill_recovery;
    assert_eq!(b4.acknowledged_frames_lost, 0);
    assert_eq!(b4.completed_tools_reusable_pct, 100.0);
    assert_eq!(b4.unresolved_intents_flagged_pct, 100.0);
    assert!(b4.offline_verify_passed);
    assert!(b4.signal_verified_sigkill);
    assert_eq!(b4.tokens_preserved_from_rework, 100_000);

    // Benchmark 5 invariants.
    assert_eq!(report.benchmark_5_concurrent_swarm.levels.len(), 3);

    // Benchmark 6 negative controls present in Markdown report.
    let md = fs::read_to_string(&md_path).unwrap();
    assert!(md.contains("Honest Limits & Negative Controls"));
    assert!(md.contains("df -T"));
}
