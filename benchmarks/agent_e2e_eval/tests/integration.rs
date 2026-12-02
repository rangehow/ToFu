//! End-to-end integration tests verifying all 3 backends (`tofu-harness-db`,
//! `sqlite-wal-full`, `jsonl-file-harness`) and all 3 scenarios (including real
//! OS `SIGKILL` crash frontier recovery and `0.0%` cross-branch leakage) under
//! compact `--quick` scale.

#![deny(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use agent_e2e_eval::crash_eval::run_scenario_b;
use agent_e2e_eval::jsonl_backend::JsonlFileBackend;
use agent_e2e_eval::orchestrator::{AgentOrchestrator, EvalScale};
use agent_e2e_eval::report::{render_markdown, run_tier_evaluation, AgentE2eEvalReport};
use agent_e2e_eval::sqlite_backend::SqliteWalBackend;
use agent_e2e_eval::tofu_backend::TofuHarnessBackend;
use agent_e2e_eval::{EnvironmentInfo, SweCodebaseCorpus};
use tofu_harness_db::Scope;

#[test]
fn scenario_a_all_three_backends_zero_leakage_and_post_merge_integrity() {
    let tmp = tempfile::tempdir().unwrap();
    let scope = Scope::new("test-tenant", "test-swe-agent").unwrap();
    let scale = EvalScale::QUICK;
    let corpus = SweCodebaseCorpus::generate(42, scale.scenario_a_base_memories, 64);

    let tofu = Arc::new(TofuHarnessBackend::open(&tmp.path().join("tofu")).unwrap());
    let tofu_res = AgentOrchestrator::new(tofu)
        .run_scenario_a(&scope, &corpus, scale)
        .unwrap();
    assert_eq!(tofu_res.cross_branch_leaks_detected, 0);
    assert_eq!(tofu_res.cross_branch_leakage_rate_pct, 0.0);
    assert!(tofu_res.post_merge_integrity_verified);
    assert!((tofu_res.context_continuation_avg_steps_scanned - 1.0).abs() < 1e-6);
    assert!((tofu_res.self_discovery_recall_rate - 1.0).abs() < 1e-6);

    let sqlite = Arc::new(SqliteWalBackend::open(&tmp.path().join("sqlite")).unwrap());
    let sqlite_res = AgentOrchestrator::new(sqlite)
        .run_scenario_a(&scope, &corpus, scale)
        .unwrap();
    assert_eq!(sqlite_res.cross_branch_leaks_detected, 0);
    assert_eq!(sqlite_res.cross_branch_leakage_rate_pct, 0.0);
    assert!(sqlite_res.post_merge_integrity_verified);
    assert!(sqlite_res.context_continuation_avg_steps_scanned > 30.0);
    assert!((sqlite_res.self_discovery_recall_rate - 1.0).abs() < 1e-6);

    let jsonl = Arc::new(JsonlFileBackend::open(&tmp.path().join("jsonl")).unwrap());
    let jsonl_res = AgentOrchestrator::new(jsonl)
        .run_scenario_a(&scope, &corpus, scale)
        .unwrap();
    assert_eq!(jsonl_res.cross_branch_leaks_detected, 0);
    assert_eq!(jsonl_res.cross_branch_leakage_rate_pct, 0.0);
    assert!(jsonl_res.post_merge_integrity_verified);
    assert!(jsonl_res.context_continuation_avg_steps_scanned > 30.0);
    assert!((jsonl_res.self_discovery_recall_rate - 1.0).abs() < 1e-6);
}

#[test]
fn scenario_b_real_sigkill_crash_economics_across_three_crashes() {
    let tmp = tempfile::tempdir().unwrap();
    let worker_exe = Path::new(env!("CARGO_BIN_EXE_agent_e2e_eval"));
    let rep = run_scenario_b(tmp.path(), worker_exe, EvalScale::QUICK).unwrap();

    assert!(rep.tofu_frontier_receipts.real_sigkill_verified);
    assert_eq!(rep.tofu_frontier_receipts.offline_verify_all_passed, Some(true));
    assert_eq!(rep.tofu_frontier_receipts.wasted_steps_recomputed, 0);
    assert_eq!(rep.tofu_frontier_receipts.wasted_tokens, 0);
    assert_eq!(rep.tofu_frontier_receipts.redundant_completed_tool_executions, 0);
    assert_eq!(rep.tofu_frontier_receipts.unresolved_intents_safely_fenced, 3);
    assert_eq!(rep.tofu_frontier_receipts.unsafe_blind_tool_reexecutions, 0);

    assert!(rep.sqlite_periodic_checkpoint.real_sigkill_verified);
    assert!(rep.sqlite_periodic_checkpoint.wasted_steps_recomputed > 0);
    assert!(rep.sqlite_periodic_checkpoint.redundant_completed_tool_executions > 0);
    assert_eq!(rep.sqlite_periodic_checkpoint.unresolved_intents_safely_fenced, 0);

    assert!(rep.jsonl_unreceipted_resume.real_sigkill_verified);
    assert_eq!(rep.jsonl_unreceipted_resume.unresolved_intents_safely_fenced, 0);
    assert_eq!(rep.jsonl_unreceipted_resume.unsafe_blind_tool_reexecutions, 3);

    assert!(
        rep.stateless_naive_restart.wasted_tokens > rep.sqlite_periodic_checkpoint.wasted_tokens
    );
}

#[test]
fn scenario_c_continuous_growth_curve_and_report_rendering() {
    let tmp = tempfile::tempdir().unwrap();
    let worker_exe = Path::new(env!("CARGO_BIN_EXE_agent_e2e_eval"));
    let tier = run_tier_evaluation("test-tier", tmp.path(), worker_exe, EvalScale::QUICK).unwrap();

    // Verify tofu scans strictly 1 step at every milestone while SQLite & JSONL scan O(N).
    for (i, &milestone) in EvalScale::QUICK.scenario_c_milestones.iter().enumerate() {
        let rt = &tier.scenario_c_continuous_loop.tofu.milestones[i];
        let rs = &tier.scenario_c_continuous_loop.sqlite.milestones[i];
        let rj = &tier.scenario_c_continuous_loop.jsonl.milestones[i];

        assert_eq!(rt.milestone_steps, milestone);
        assert_eq!(rt.full_rebuilds, 0);
        assert!((rt.avg_steps_scanned - 1.0).abs() < 1e-6);
        assert!(rs.avg_steps_scanned >= (milestone - EvalScale::QUICK.scenario_c_probe_turns) as f64);
        assert!(rj.avg_steps_scanned >= (milestone - EvalScale::QUICK.scenario_c_probe_turns) as f64);
    }

    let report = AgentE2eEvalReport {
        environment: EnvironmentInfo::collect(),
        scale: EvalScale::QUICK,
        tiers: vec![tier],
    };
    let json = serde_json::to_string_pretty(&report).unwrap();
    let parsed: AgentE2eEvalReport = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.tiers.len(), 1);

    let md = render_markdown(&parsed);
    assert!(md.contains("Scenario A — Deep Research / SWE Tree-of-Thought Exploration"));
    assert!(md.contains("Scenario B — Mid-Flight Crash & Resume Economics"));
    assert!(md.contains("Scenario C —"));
    assert!(md.contains("Honest Methodology, Scope & Engineering Trade-Offs"));
}
