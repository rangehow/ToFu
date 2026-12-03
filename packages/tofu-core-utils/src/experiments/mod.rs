//! Pure-Rust `experiments` domain module (`exp_*` RPC operations).

pub mod builtins;
pub mod contracts;
pub mod decision;
pub mod registry;
pub mod service;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "exp_canonical_json",
    "exp_canonical_clone",
    "exp_document_digest",
    "exp_prepare_spec_resolution",
    "exp_finalize_spec_resolution",
    "exp_validate_resolved_spec",
    "exp_bootstrap_mean_difference",
    "exp_sample_ratio_mismatch",
    "exp_analyze_context_cost",
    "exp_implementation_digest",
    "exp_validate_provider",
    "exp_registry_check_register",
    "exp_registry_validate_version",
    "exp_registry_select_version",
    "exp_registry_catalog",
    "exp_assign",
    "exp_check_provider_identity",
    "exp_finalize_assignment",
    "exp_compile_application_plan",
    "exp_compile_metric_plan",
    "exp_validate_metric_values",
    "exp_builtin_defs",
    "exp_build_context_cost_raw_spec",
    "exp_build_long_agent_raw_spec",
    "exp_context_cost_strategy_op",
    "exp_long_agent_strategy_op",
    "exp_context_cost_extract_metric",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "exp_canonical_json" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(contracts::canonical_json(value)?))
        }
        "exp_canonical_clone" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            contracts::canonical_clone(value)
        }
        "exp_document_digest" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(contracts::document_digest(value)?))
        }
        "exp_prepare_spec_resolution" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            contracts::prepare_spec_resolution(raw)
        }
        "exp_finalize_spec_resolution" => contracts::finalize_spec_resolution(payload),
        "exp_validate_resolved_spec" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            contracts::validate_resolved_spec(raw, payload.get("expected_digest"))
        }
        "exp_bootstrap_mean_difference" => decision::bootstrap_mean_difference(payload),
        "exp_sample_ratio_mismatch" => decision::sample_ratio_mismatch(payload),
        "exp_analyze_context_cost" => {
            let inner = payload.get("payload").unwrap_or(payload);
            decision::analyze_context_cost(inner)
        }
        "exp_implementation_digest" => registry::implementation_digest(payload),
        "exp_validate_provider" => registry::validate_provider(payload),
        "exp_registry_check_register" => registry::registry_check_register(payload),
        "exp_registry_validate_version" => registry::registry_validate_version(payload),
        "exp_registry_select_version" => registry::registry_select_version(payload),
        "exp_registry_catalog" => registry::registry_catalog(payload),
        "exp_assign" => service::assign_experiment(payload),
        "exp_check_provider_identity" => service::check_provider_identity(payload),
        "exp_finalize_assignment" => service::finalize_assignment(payload),
        "exp_compile_application_plan" => service::compile_application_plan(payload),
        "exp_compile_metric_plan" => service::compile_metric_plan(payload),
        "exp_validate_metric_values" => service::validate_metric_values(payload),
        "exp_builtin_defs" => Ok(builtins::builtin_defs()),
        "exp_build_context_cost_raw_spec" => builtins::build_context_cost_raw_spec(payload),
        "exp_build_long_agent_raw_spec" => builtins::build_long_agent_raw_spec(payload),
        "exp_context_cost_strategy_op" => builtins::context_cost_strategy_op(payload),
        "exp_long_agent_strategy_op" => builtins::long_agent_strategy_op(payload),
        "exp_context_cost_extract_metric" => builtins::context_cost_extract_metric(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown experiments op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_resolved_spec() -> Value {
        let mut state = RpcState::new();
        let raw = dispatch(
            &mut state,
            "exp_build_context_cost_raw_spec",
            &json!({
                "experiment_id": "unit-cost-v1",
                "traffic_percent": 100,
                "treatment_percent": 50,
                "minimum_sample_size": 10,
            }),
        )
        .expect("build context cost raw spec");
        let prepared = dispatch(
            &mut state,
            "exp_prepare_spec_resolution",
            &json!({"raw": raw}),
        )
        .expect("prepare spec");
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
        dispatch(
            &mut state,
            "exp_finalize_spec_resolution",
            &json!({
                "prepared": prepared,
                "resolvedArms": resolved_arms,
                "resolvedMetrics": resolved_metrics,
                "resolvedAnalyzer": {
                    "pluginId": "tofu.context-cost",
                    "analyzerId": "clustered-bootstrap-v1",
                    "pluginVersion": "2.0.0",
                    "implementationDigest": digest,
                }
            }),
        )
        .expect("finalize spec")
    }

    #[test]
    fn canonical_json_sorts_keys_and_matches_python_floats() {
        let mut state = RpcState::new();
        let out = dispatch(
            &mut state,
            "exp_canonical_json",
            &json!({"value": {"b": 1e-6_f64, "a": 1.0_f64, "c": 1e16_f64, "d": "é"}}),
        )
        .expect("canonical json");
        assert_eq!(
            out.as_str().expect("str"),
            r#"{"a":1.0,"b":1e-06,"c":1e+16,"d":"é"}"#
        );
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

        let mut state = RpcState::new();
        let res = dispatch(
            &mut state,
            "exp_bootstrap_mean_difference",
            &json!({
                "control": [0.2, 0.25, 0.18, 0.22, 0.19],
                "candidate": [0.1, 0.12, 0.09, 0.11, 0.08],
                "confidence": 0.95,
                "seed": "abc:cost",
                "iterations": 200,
            }),
        )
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

        let mut state = RpcState::new();
        let srm = dispatch(
            &mut state,
            "exp_sample_ratio_mismatch",
            &json!({
                "observed": {"control": 100, "optimized": 50},
                "expected_bps": {"control": 5000, "optimized": 5000},
                "alpha": 0.001,
            }),
        )
        .expect("srm");
        assert_eq!(srm["tested"], json!(true));
        assert_eq!(srm["mismatch"], json!(true));
        assert_eq!(srm["pValue"], json!(4.4557e-05));
        assert_eq!(srm["chiSquare"], json!(16.666_667));
    }

    #[test]
    fn spec_validation_assignment_and_decision_promote() {
        let mut state = RpcState::new();
        let spec = sample_resolved_spec();

        let validated = dispatch(
            &mut state,
            "exp_validate_resolved_spec",
            &json!({"raw": spec, "expected_digest": spec["specDigest"]}),
        )
        .expect("validate spec");
        assert_eq!(validated["specDigest"], spec["specDigest"]);

        let mut tampered = spec.clone();
        tampered["enrollmentBps"] = json!(0);
        let err = dispatch(
            &mut state,
            "exp_validate_resolved_spec",
            &json!({"raw": tampered}),
        )
        .expect_err("tampered spec must fail");
        assert_eq!(err.error_type, "ExperimentContractError");
        assert!(err.message.contains("specDigest mismatch"));

        let first = dispatch(
            &mut state,
            "exp_assign",
            &json!({"spec": spec, "owner_id": 1, "unit_id": "conv-1"}),
        )
        .expect("assign 1");
        let second = dispatch(
            &mut state,
            "exp_assign",
            &json!({"spec": spec, "owner_id": 2, "unit_id": "conv-1"}),
        )
        .expect("assign 2");
        assert_ne!(first["subjectDigest"], second["subjectDigest"]);
        assert_eq!(first["status"], json!("assigned"));

        let ctrl_costs = [0.20_f64; 20];
        let opt_costs = [0.10_f64; 20];
        let ones = [1.0_f64; 20];
        let ctrl_lat = [100.0_f64; 20];
        let opt_lat = [105.0_f64; 20];
        let decision = dispatch(
            &mut state,
            "exp_analyze_context_cost",
            &json!({
                "payload": {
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
                }
            }),
        )
        .expect("analyze");
        assert_eq!(decision["status"], json!("promote"));
        assert_eq!(decision["promotionEligible"], json!(true));
    }

    #[test]
    fn long_agent_combined_guard_and_strategy_ops() {
        let mut state = RpcState::new();
        let err = dispatch(
            &mut state,
            "exp_build_long_agent_raw_spec",
            &json!({
                "experiment_id": "combined-early",
                "candidate_strategy": "combined_v2",
                "enrollment_percent": 10,
                "minimum_sample_size": 20,
                "independently_winning": [],
            }),
        )
        .expect_err("combined_v2 must require winners");
        assert!(err.message.contains("independently winning"));

        let ablate = dispatch(
            &mut state,
            "exp_build_long_agent_raw_spec",
            &json!({
                "experiment_id": "ablate-url",
                "candidate_strategy": "prompt_ablate_url",
                "enrollment_percent": 10,
                "minimum_sample_size": 20,
            }),
        )
        .expect("ablation spec");
        assert_eq!(
            ablate["arms"][0]["strategy"]["strategyId"],
            json!("prompt_lean_kimi")
        );
        assert_eq!(
            ablate["arms"][1]["strategy"]["strategyId"],
            json!("prompt_ablate_url")
        );

        let conflict = dispatch(
            &mut state,
            "exp_long_agent_strategy_op",
            &json!({"action": "conflict", "config": {"tools.resultEnvelope": "v2"}}),
        )
        .expect("conflict");
        assert_eq!(conflict, json!("request_override"));
    }

    #[test]
    fn registry_version_selection_and_metric_validation() {
        let mut state = RpcState::new();
        let err = dispatch(
            &mut state,
            "exp_registry_select_version",
            &json!({
                "kind": "strategy",
                "plugin_id": "test.exp",
                "capability_id": "variant",
                "version": Value::Null,
                "available_versions": ["2.0.0", "1.0.0"],
            }),
        )
        .expect_err("ambiguous");
        assert_eq!(err.error_type, "ExperimentPluginError");
        assert!(err.message.contains("1.0.0, 2.0.0"));

        let validated = dispatch(
            &mut state,
            "exp_validate_metric_values",
            &json!({"values": {"a/score": 7, "a/flag": true, "a/missing": Value::Null}}),
        )
        .expect("validate metrics");
        assert_eq!(validated["a/score"], json!(7.0));
        assert_eq!(validated["a/flag"], json!(true));
        assert_eq!(validated["a/missing"], Value::Null);
    }
}
