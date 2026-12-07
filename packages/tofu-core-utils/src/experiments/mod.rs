//! Pure-Rust `experiments` domain module.

pub mod builtins;
pub mod contracts;
pub mod decision;
pub mod registry;
pub mod service;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn sample_resolved_spec() -> Value {
        let raw = builtins::build_context_cost_raw_spec(&json!({
            "experiment_id": "unit-cost-v1",
            "traffic_percent": 100,
            "treatment_percent": 50,
            "minimum_sample_size": 10,
        }))
        .expect("build context cost raw spec");
        let prepared = contracts::prepare_spec_resolution(&raw).expect("prepare spec");
        let digest = "a".repeat(64);
        let resolved_arms: Vec<Value> = prepared["arms"]
            .as_array()
            .expect("arms")
            .iter()
            .map(|arm| {
                json!({
                    "id": arm["id"],
                    "allocationBps": arm["allocationBps"],
                    "strategy": {
                        "pluginId": arm["pluginId"],
                        "strategyId": arm["strategyId"],
                        "pluginVersion": "2.0.0",
                        "implementationDigest": digest,
                        "config": arm["config"],
                    }
                })
            })
            .collect();
        let resolved_metrics: Vec<Value> = [
            ("cost.usd", "usd", "decrease"),
            ("quality.oracle_passed", "boolean", "increase"),
            ("latency.ms", "milliseconds", "guardrail"),
            ("health.terminal_without_error", "boolean", "guardrail"),
        ]
        .into_iter()
        .map(|(mid, unit, dir)| {
            json!({
                "pluginId": "tofu.context-cost",
                "metricId": mid,
                "pluginVersion": "2.0.0",
                "implementationDigest": digest,
                "unit": unit,
                "direction": dir,
            })
        })
        .collect();
        contracts::finalize_spec_resolution(&json!({
            "prepared": prepared,
            "resolvedArms": resolved_arms,
            "resolvedMetrics": resolved_metrics,
            "resolvedAnalyzer": {
                "pluginId": "tofu.context-cost",
                "analyzerId": "clustered-bootstrap-v1",
                "pluginVersion": "2.0.0",
                "implementationDigest": digest,
            }
        }))
        .expect("finalize spec")
    }

    #[test]
    fn canonical_json_sorts_keys_and_matches_python_floats() {
        let out = contracts::canonical_json(
            &json!({"b": 1e-6_f64, "a": 1.0_f64, "c": 1e16_f64, "d": "é"}),
        )
        .expect("canonical json");
        assert_eq!(out, r#"{"a":1.0,"b":1e-06,"c":1e+16,"d":"é"}"#);
    }

    #[test]
    fn mt19937_and_bootstrap_match_cpython_golden() {
        let mut rng = decision::PyMt19937::from_u64_seed(0xb3a5_7648_2afd_68a3);
        let draws: Vec<u32> = (0..4).map(|_| rng.genrand_u32()).collect();
        assert_eq!(
            draws,
            [1_155_380_264, 3_739_527_641, 1_526_130_324, 2_668_481_347]
        );

        let mut rng2 = decision::PyMt19937::from_u64_seed(0xb3a5_7648_2afd_68a3);
        let choices: Vec<usize> = (0..10).map(|_| rng2.randbelow(5)).collect();
        assert_eq!(choices, [2, 2, 4, 1, 3, 0, 0, 2, 4, 0]);
        let res = decision::bootstrap_mean_difference(&json!({
            "control": [0.2, 0.25, 0.18, 0.22, 0.19],
            "candidate": [0.1, 0.12, 0.09, 0.11, 0.08],
            "confidence": 0.95,
            "seed": "abc:cost",
            "iterations": 200,
        }))
        .expect("bootstrap");
        assert_eq!(res["estimate"], json!(-0.108));
        assert_eq!(res["lower"], json!(-0.136));
        assert_eq!(res["upper"], json!(-0.084));
        assert_eq!(res["iterations"], json!(200));
    }

    #[test]
    fn erfc_and_srm_match_cpython_golden() {
        assert!((decision::erfc_f64(0.0) - 1.0).abs() < 1e-15);
        assert!((decision::erfc_f64(0.5) - 0.479_500_122_186_953_5).abs() < 1e-14);
        assert!((decision::erfc_f64(1.0) - 0.157_299_207_050_285_13).abs() < 1e-14);
        assert!((decision::erfc_f64(3.0) - 2.209_049_699_858_543_8e-5).abs() < 1e-18);
        let srm = decision::sample_ratio_mismatch(&json!({
            "observed": {"control": 100, "optimized": 50},
            "expected_bps": {"control": 5000, "optimized": 5000},
            "alpha": 0.001,
        }))
        .expect("srm");
        assert_eq!(srm["tested"], json!(true));
        assert_eq!(srm["mismatch"], json!(true));
        assert_eq!(srm["pValue"], json!(4.4557e-05));
        assert_eq!(srm["chiSquare"], json!(16.666_667));
    }

    #[test]
    fn spec_validation_assignment_and_decision_promote() {
        let spec = sample_resolved_spec();

        let validated =
            contracts::validate_resolved_spec(&spec, Some(&spec["specDigest"]))
                .expect("validate spec");
        assert_eq!(validated["specDigest"], spec["specDigest"]);

        let mut tampered = spec.clone();
        tampered["enrollmentBps"] = json!(0);
        let err = contracts::validate_resolved_spec(&tampered, None)
            .expect_err("tampered spec must fail");
        assert_eq!(err.error_type, "ExperimentContractError");
        assert!(err.message.contains("specDigest mismatch"));

        let first = service::assign_experiment(&json!({
            "spec": spec, "owner_id": 1, "unit_id": "conv-1"
        }))
        .expect("assign 1");
        let second = service::assign_experiment(&json!({
            "spec": spec, "owner_id": 2, "unit_id": "conv-1"
        }))
        .expect("assign 2");
        assert_ne!(first["subjectDigest"], second["subjectDigest"]);
        assert_eq!(first["status"], json!("assigned"));

        let ctrl_costs = [0.20_f64; 20];
        let opt_costs = [0.10_f64; 20];
        let ones = [1.0_f64; 20];
        let ctrl_lat = [100.0_f64; 20];
        let opt_lat = [105.0_f64; 20];
        let decision = decision::analyze_context_cost(&json!({
            "spec": spec,
            "arms": {
                "control": {
                    "assignedUnits": 20,
                    "fullyPricedCosts": ctrl_costs,
                    "pricingCoverage": 1.0,
                    "qualityByUnit": ones,
                    "latencyByUnit": ctrl_lat,
                },
                "optimized": {
                    "assignedUnits": 20,
                    "fullyPricedCosts": opt_costs,
                    "pricingCoverage": 1.0,
                    "qualityByUnit": ones,
                    "latencyByUnit": opt_lat,
                },
            },
            "observedSpecDigests": [spec["specDigest"]],
            "analysisClosed": true,
            "analysisStartVerified": true,
            "analysisSealVerified": true,
            "fixedHorizonReached": true,
        }))
        .expect("analyze");
        assert_eq!(decision["status"], json!("promote"));
        assert_eq!(decision["promotionEligible"], json!(true));
    }

    #[test]
    fn long_agent_combined_guard_and_strategy_ops() {
        let err = builtins::build_long_agent_raw_spec(&json!({
            "experiment_id": "combined-early",
            "candidate_strategy": "combined_v2",
            "enrollment_percent": 10,
            "minimum_sample_size": 20,
            "independently_winning": [],
        }))
        .expect_err("combined_v2 must require winners");
        assert!(err.message.contains("independently winning"));

        let ablate = builtins::build_long_agent_raw_spec(&json!({
            "experiment_id": "ablate-url",
            "candidate_strategy": "prompt_ablate_url",
            "enrollment_percent": 10,
            "minimum_sample_size": 20,
        }))
        .expect("ablation spec");
        assert_eq!(
            ablate["arms"][0]["strategy"]["strategyId"],
            json!("prompt_lean_kimi")
        );
        assert_eq!(
            ablate["arms"][1]["strategy"]["strategyId"],
            json!("prompt_ablate_url")
        );

        let conflict = builtins::long_agent_strategy_op(&json!({
            "action": "conflict", "config": {"tools.resultEnvelope": "v2"}
        }))
        .expect("conflict");
        assert_eq!(conflict, json!("request_override"));
    }

    #[test]
    fn registry_version_selection_and_metric_validation() {
        let err = registry::registry_select_version(&json!({
            "kind": "strategy",
            "plugin_id": "test.exp",
            "capability_id": "variant",
            "version": Value::Null,
            "available_versions": ["2.0.0", "1.0.0"],
        }))
        .expect_err("ambiguous");
        assert_eq!(err.error_type, "ExperimentPluginError");
        assert!(err.message.contains("1.0.0, 2.0.0"));

        let validated = service::validate_metric_values(&json!({
            "values": {"a/score": 7, "a/flag": true, "a/missing": Value::Null}
        }))
        .expect("validate metrics");
        assert_eq!(validated["a/score"], json!(7.0));
        assert_eq!(validated["a/flag"], json!(true));
        assert_eq!(validated["a/missing"], Value::Null);
    }
}
