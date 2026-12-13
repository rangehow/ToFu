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

        let validated = contracts::validate_resolved_spec(&spec, Some(&spec["specDigest"]))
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

        let err = service::validate_metric_values(&json!({
            "values": {"a/bad": {"__nonfinite__": true}}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ExperimentPluginError");
        assert!(err.message.contains("non-finite"));

        let err = service::validate_metric_values(&json!({
            "values": {"a/bad": "not-a-number"}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ExperimentPluginError");
        assert!(err.message.contains("non-numeric"));
    }

    #[test]
    fn registry_digest_provider_validation_registration_and_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("provider.py");
        std::fs::write(&file, b"def run(): return 1\n").unwrap();
        let digest = registry::implementation_digest(&json!({"path": file.to_str().unwrap()}))
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(digest.len(), 64);

        let err = registry::implementation_digest(
            &json!({"path": dir.path().join("missing.py").to_str().unwrap()}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "FileNotFoundError");
        let err = registry::implementation_digest(&json!({"path": dir.path().to_str().unwrap()}))
            .unwrap_err();
        assert_eq!(err.error_type, "IsADirectoryError");

        // validate_provider covers strategy, metric, analyzer, plugin, and invalid rejections
        assert_eq!(
            registry::validate_provider(&json!({
                "kind": "strategy",
                "plugin_id": "tofu.demo",
                "capability_id": "arm_a",
                "version": "1.0.0",
                "digest": digest,
                "callbacks_callable": true,
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let err = registry::validate_provider(&json!({
            "kind": "strategy",
            "plugin_id": "tofu.demo",
            "capability_id": "arm_a",
            "version": "1.0.0",
            "digest": digest,
            "callbacks_callable": false,
        }))
        .unwrap_err();
        assert!(err.message.contains("callbacks must be callable"));

        assert_eq!(
            registry::validate_provider(&json!({
                "kind": "metric",
                "plugin_id": "tofu.demo",
                "capability_id": "cost.usd",
                "version": "1.0.0",
                "digest": digest,
                "direction": "decrease",
                "unit": "usd",
                "extract_callable": true,
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let err = registry::validate_provider(&json!({
            "kind": "metric",
            "plugin_id": "tofu.demo",
            "capability_id": "cost.usd",
            "version": "1.0.0",
            "digest": digest,
            "direction": "sideways",
            "unit": "usd",
            "extract_callable": true,
        }))
        .unwrap_err();
        assert!(err.message.contains("direction is unsupported"));

        assert_eq!(
            registry::validate_provider(&json!({
                "kind": "analyzer",
                "plugin_id": "tofu.demo",
                "capability_id": "boot",
                "version": "1.0.0",
                "digest": digest,
                "analyze_callable": true,
            }))
            .unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            registry::validate_provider(&json!({
                "kind": "plugin",
                "plugin_id": "tofu.demo",
                "version": "1.0.0",
                "providers": [{"plugin_id": "tofu.demo", "version": "1.0.0"}],
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let err = registry::validate_provider(&json!({
            "kind": "plugin",
            "plugin_id": "tofu.demo",
            "version": "1.0.0",
            "providers": [{"plugin_id": "other.plugin", "version": "1.0.0"}],
        }))
        .unwrap_err();
        assert!(err.message.contains("identity must match"));

        // registry_check_register accepts clean registration and refuses duplicate/existing conflicts
        assert_eq!(
            registry::registry_check_register(&json!({
                "plugin_id": "tofu.demo",
                "version": "1.0.0",
                "strategy_keys": [["tofu.demo", "s1", "1.0.0"]],
                "metric_keys": [["tofu.demo", "m1", "1.0.0"]],
                "analyzer_keys": [["tofu.demo", "a1", "1.0.0"]],
                "existing_plugins": [],
                "existing_strategies": [],
                "existing_metrics": [],
                "existing_analyzers": [],
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let err = registry::registry_check_register(&json!({
            "plugin_id": "tofu.demo",
            "version": "1.0.0",
            "strategy_keys": [["tofu.demo", "s1", "1.0.0"], ["tofu.demo", "s1", "1.0.0"]],
        }))
        .unwrap_err();
        assert!(err.message.contains("duplicate capability"));

        let err = registry::registry_check_register(&json!({
            "plugin_id": "tofu.demo",
            "version": "1.0.0",
            "existing_plugins": [["tofu.demo", "1.0.0"]],
        }))
        .unwrap_err();
        assert!(err.message.contains("already registered"));

        let err = registry::registry_check_register(&json!({
            "plugin_id": "tofu.demo",
            "version": "2.0.0",
            "metric_keys": [["tofu.demo", "m1", "2.0.0"]],
            "existing_metrics": [["tofu.demo", "m1", "2.0.0"]],
        }))
        .unwrap_err();
        assert!(err.message.contains("capability already registered"));

        // registry_validate_version & registry_select_version exact/missing
        assert_eq!(
            registry::registry_validate_version(&json!({"version": null})).unwrap(),
            Value::Null
        );
        assert_eq!(
            registry::registry_validate_version(&json!({"version": "1.2.3"})).unwrap(),
            json!("1.2.3")
        );
        let err =
            registry::registry_validate_version(&json!({"version": "bad version!"})).unwrap_err();
        assert!(err.message.contains("version is invalid"));

        assert_eq!(
            registry::registry_select_version(&json!({
                "kind": "strategy",
                "plugin_id": "tofu.demo",
                "capability_id": "s1",
                "version": "2.0.0",
                "available_versions": ["1.0.0", "2.0.0"],
            }))
            .unwrap(),
            json!("2.0.0")
        );
        let err = registry::registry_select_version(&json!({
            "kind": "strategy",
            "plugin_id": "tofu.demo",
            "capability_id": "s1",
            "version": "3.0.0",
            "available_versions": ["1.0.0"],
        }))
        .unwrap_err();
        assert!(err.message.contains("unavailable"));

        // registry_catalog sorts deterministically by (pluginId, version)
        let cat = registry::registry_catalog(&json!({
            "plugins": [
                {"pluginId": "z.plug", "version": "1.0.0"},
                {"pluginId": "a.plug", "version": "2.0.0"},
                {"pluginId": "a.plug", "version": "1.0.0"},
            ]
        }))
        .unwrap();
        assert_eq!(cat["contractVersion"], "tofu.experiment-plugin-catalog/v1");
        assert_eq!(cat["plugins"][0]["pluginId"], "a.plug");
        assert_eq!(cat["plugins"][0]["version"], "1.0.0");
        assert_eq!(cat["plugins"][2]["pluginId"], "z.plug");
    }

    #[test]
    fn service_plans_provider_identity_and_assignment_lifecycle() {
        let spec = sample_resolved_spec();
        let digest = "a".repeat(64);

        let app_plan = service::compile_application_plan(&json!({"spec": &spec})).unwrap();
        assert_eq!(app_plan["strategies"].as_array().unwrap().len(), 2);

        let metric_plan = service::compile_metric_plan(&json!({"spec": &spec})).unwrap();
        assert_eq!(metric_plan["metrics"].as_array().unwrap().len(), 4);
        assert_eq!(
            metric_plan["metrics"][0]["key"],
            "tofu.context-cost/cost.usd"
        );

        assert_eq!(
            service::check_provider_identity(&json!({
                "reference": {"pluginVersion": "2.0.0", "implementationDigest": &digest},
                "version": "2.0.0",
                "implementation_digest": &digest,
            }))
            .unwrap(),
            Value::Bool(true)
        );
        let err = service::check_provider_identity(&json!({
            "reference": {"pluginVersion": "2.0.0", "implementationDigest": &digest},
            "version": "2.0.0",
            "implementation_digest": "b".repeat(64),
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ExperimentPluginError");
        assert!(err.message.contains("differs from resolved specification"));

        let assigned = service::assign_experiment(&json!({
            "spec": &spec, "owner_id": 7, "unit_id": "conv-abc", "validated": true
        }))
        .unwrap();
        let applied = service::finalize_assignment(&json!({
            "assignment": &assigned, "outcome": "applied", "now_ms": 1_700_000_000_000_i64
        }))
        .unwrap();
        assert_eq!(applied["exposureStatus"], "applied");
        assert_eq!(applied["exposedAt"], 1_700_000_000_000_i64);

        let excluded = service::finalize_assignment(&json!({
            "assignment": &assigned, "outcome": "excluded", "reason": "request_override"
        }))
        .unwrap();
        assert_eq!(excluded["status"], "excluded");
        assert_eq!(excluded["exposureStatus"], "not_applied");
        assert_eq!(excluded["reason"], "request_override");

        let failed = service::finalize_assignment(&json!({
            "assignment": &assigned, "outcome": "failed"
        }))
        .unwrap();
        assert_eq!(failed["status"], "application_failed");
        assert_eq!(failed["exposureStatus"], "failed");

        let err = service::finalize_assignment(&json!({
            "assignment": &assigned, "outcome": "bogus"
        }))
        .unwrap_err();
        assert!(err.message.contains("unknown assignment outcome"));
    }

    #[test]
    fn builtins_strategies_metrics_and_decision_guardrail_verdicts() {
        let defs = builtins::builtin_defs();
        assert!(defs["contextCost"]["strategies"].is_array());
        assert!(defs["longAgent"]["policies"].is_object());

        // context_cost_strategy_op: resolve, conflict, apply, and error cases
        let resolved_cc = builtins::context_cost_strategy_op(&json!({
            "action": "resolve", "strategy_id": "optimized", "raw": {}
        }))
        .unwrap();
        assert_eq!(resolved_cc["mcpToolExposure"], "auto");

        let err = builtins::context_cost_strategy_op(&json!({
            "action": "resolve", "strategy_id": "optimized", "raw": {"mcpToolExposure": "tampered"}
        }))
        .unwrap_err();
        assert!(err.message.contains("fixed by its plugin version"));

        assert_eq!(
            builtins::context_cost_strategy_op(&json!({
                "action": "conflict", "config": {"mcpToolExposure": "inline"}
            }))
            .unwrap(),
            json!("request_override")
        );
        assert_eq!(
            builtins::context_cost_strategy_op(&json!({"action": "conflict", "config": {}}))
                .unwrap(),
            Value::Null
        );
        let applied_cc = builtins::context_cost_strategy_op(&json!({
            "action": "apply",
            "config": {"other": 1},
            "policy": resolved_cc,
        }))
        .unwrap();
        assert_eq!(applied_cc["mcpToolExposure"], "auto");
        assert_eq!(applied_cc["other"], 1);

        // long_agent_strategy_op: resolve & apply
        let resolved_la = builtins::long_agent_strategy_op(&json!({
            "action": "resolve", "strategy_id": "prompt_lean_kimi", "raw": {}
        }))
        .unwrap();
        let applied_la = builtins::long_agent_strategy_op(&json!({
            "action": "apply", "config": {}, "policy": resolved_la
        }))
        .unwrap();
        assert!(applied_la["responses"]["promptProfile"].is_string());
        assert!(applied_la["tools"]["schemaBudgetTokens"].is_i64());

        // context_cost_extract_metric covers all 4 metrics and rejects unknown metric
        let outcome = json!({
            "metrics": {"costUsd": 0.42},
            "quality": {"oraclePassed": true, "terminalWithoutError": false},
            "latencyMs": "125.5",
        });
        assert_eq!(
            builtins::context_cost_extract_metric(
                &json!({"metric_id": "cost.usd", "outcome": &outcome})
            )
            .unwrap(),
            json!(0.42)
        );
        assert_eq!(
            builtins::context_cost_extract_metric(
                &json!({"metric_id": "quality.oracle_passed", "outcome": &outcome})
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            builtins::context_cost_extract_metric(
                &json!({"metric_id": "latency.ms", "outcome": &outcome})
            )
            .unwrap(),
            json!(125.5)
        );
        assert_eq!(
            builtins::context_cost_extract_metric(
                &json!({"metric_id": "health.terminal_without_error", "outcome": &outcome})
            )
            .unwrap(),
            json!(false)
        );
        let err = builtins::context_cost_extract_metric(
            &json!({"metric_id": "unknown", "outcome": &outcome}),
        )
        .unwrap_err();
        assert!(err.message.contains("unknown context-cost metric_id"));

        // Decision verdict branches: collecting, do_not_promote (cost increase), invalid_data (SRM)
        let spec = sample_resolved_spec();
        let collecting = decision::analyze_context_cost(&json!({
            "spec": &spec,
            "arms": {
                "control": {"assignedUnits": 3, "fullyPricedCosts": [0.2, 0.2, 0.2], "pricingCoverage": 1.0, "qualityByUnit": [1.0, 1.0, 1.0], "latencyByUnit": [100.0, 100.0, 100.0]},
                "optimized": {"assignedUnits": 3, "fullyPricedCosts": [0.1, 0.1, 0.1], "pricingCoverage": 1.0, "qualityByUnit": [1.0, 1.0, 1.0], "latencyByUnit": [100.0, 100.0, 100.0]},
            },
            "observedSpecDigests": [spec["specDigest"]],
            "analysisClosed": false,
            "analysisStartVerified": true,
            "analysisSealVerified": false,
            "fixedHorizonReached": false,
        }))
        .unwrap();
        assert_eq!(collecting["status"], "collecting");
        assert_eq!(collecting["promotionEligible"], false);

        let c20_low = vec![0.10_f64; 20];
        let c20_high = vec![0.30_f64; 20];
        let ones20 = vec![1.0_f64; 20];
        let lat20 = vec![100.0_f64; 20];
        let worse_cost = decision::analyze_context_cost(&json!({
            "spec": &spec,
            "arms": {
                "control": {"assignedUnits": 20, "fullyPricedCosts": &c20_low, "pricingCoverage": 1.0, "qualityByUnit": &ones20, "latencyByUnit": &lat20},
                "optimized": {"assignedUnits": 20, "fullyPricedCosts": &c20_high, "pricingCoverage": 1.0, "qualityByUnit": &ones20, "latencyByUnit": &lat20},
            },
            "observedSpecDigests": [spec["specDigest"]],
            "analysisClosed": true,
            "analysisStartVerified": true,
            "analysisSealVerified": true,
            "fixedHorizonReached": true,
        }))
        .unwrap();
        assert_eq!(worse_cost["status"], "do_not_promote");
        assert_eq!(worse_cost["promotionEligible"], false);

        let c100 = vec![0.20_f64; 100];
        let ones100 = vec![1.0_f64; 100];
        let lat100 = vec![100.0_f64; 100];
        let srm_bad = decision::analyze_context_cost(&json!({
            "spec": &spec,
            "arms": {
                "control": {"assignedUnits": 100, "fullyPricedCosts": &c100, "pricingCoverage": 1.0, "qualityByUnit": &ones100, "latencyByUnit": &lat100},
                "optimized": {"assignedUnits": 20, "fullyPricedCosts": &c20_low, "pricingCoverage": 1.0, "qualityByUnit": &ones20, "latencyByUnit": &lat20},
            },
            "observedSpecDigests": [spec["specDigest"]],
            "analysisClosed": true,
            "analysisStartVerified": true,
            "analysisSealVerified": true,
            "fixedHorizonReached": true,
        }))
        .unwrap();
        assert_eq!(srm_bad["status"], "invalid_data");
    }
}
