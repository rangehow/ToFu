//! Pure-Rust `key_stats` domain module.
//!
//! Owns all pure state-machine transitions, document validation & normalization,
//! daily billing-stop carryover, face-to-account namespace folding, telemetry
//! coalescing & replay, commit transaction planning, admission & last-resort
//! selection, stats projection, and quota-recovery evidence evaluation.

mod enable;
mod model;
mod mutations;
mod normalize;
mod query;
mod recovery;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

use enable::{
    credential_auto_disabled, eval_is_key_enabled, eval_is_key_refused, eval_probe_due,
    is_last_resort, pick_last_resort, rank_for_last_resort, raw_enabled,
};
use model::{managed_billing_stop, new_entry, pair_key, telemetry_path};
use mutations::{
    apply_decision_op, commit_batch_op, load_document_op, record_telemetry_op, replay_pending,
    requeue_failed,
};
use normalize::{carried_billing_stops, fold_namespaces, normalise_document};
use query::{project_all_stats_op, project_today_stats_op};
use recovery::{probe_flight_key_op, recovery_admission_op};

pub const OP_NAMES: &[&str] = &[
    "ks_new_entry",
    "ks_pair_key",
    "ks_telemetry_path",
    "ks_managed_billing_stop",
    "ks_normalise_document",
    "ks_carried_billing_stops",
    "ks_fold_namespaces",
    "ks_load_document",
    "ks_commit_batch",
    "ks_record_telemetry",
    "ks_apply_decision",
    "ks_replay_pending",
    "ks_requeue_failed",
    "ks_raw_enabled",
    "ks_credential_auto_disabled",
    "ks_rank_last_resort",
    "ks_pick_last_resort",
    "ks_is_last_resort",
    "ks_is_key_enabled",
    "ks_is_key_refused",
    "ks_probe_due",
    "ks_project_today_stats",
    "ks_project_all_stats",
    "ks_recovery_admission",
    "ks_probe_flight_key",
];

fn extract_siblings(payload: &Value) -> Vec<String> {
    payload
        .get("siblings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    let empty_map = Map::new();
    match op {
        "ks_new_entry" => Ok(Value::Object(new_entry())),
        "ks_pair_key" => {
            let provider_id = payload
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key_name = payload
                .get("key_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(pair_key(provider_id, key_name)))
        }
        "ks_telemetry_path" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(telemetry_path(path)))
        }
        "ks_managed_billing_stop" => {
            let entry = payload.get("entry").and_then(Value::as_object);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(managed_billing_stop(entry, model)))
        }
        "ks_normalise_document" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            let today = payload.get("today").and_then(Value::as_str).unwrap_or("");
            let (document, stored_day) = normalise_document(raw, today)?;
            Ok(json!({
                "document": document,
                "stored_day": stored_day,
            }))
        }
        "ks_carried_billing_stops" => {
            let stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Object(carried_billing_stops(stats)))
        }
        "ks_fold_namespaces" => {
            let mut stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut overrides = payload
                .get("overrides")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mapping = payload
                .get("mapping")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let (changed, warnings) = fold_namespaces(&mut stats, &mut overrides, mapping);
            Ok(json!({
                "changed": changed,
                "stats": Value::Object(stats),
                "overrides": Value::Object(overrides),
                "warnings": warnings,
            }))
        }
        "ks_load_document" => load_document_op(payload),
        "ks_commit_batch" => commit_batch_op(payload),
        "ks_record_telemetry" => record_telemetry_op(payload),
        "ks_apply_decision" => apply_decision_op(payload),
        "ks_replay_pending" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let mut document = payload.get("document").cloned().unwrap_or_else(
                || json!({"day": "", "stats": {}, "overrides": {}, "generation": 0}),
            );
            let empty_vec = Vec::new();
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec);
            replay_pending(&mut document, path, items);
            Ok(document)
        }
        "ks_requeue_failed" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let empty_vec = Vec::new();
            let batch = payload
                .get("batch")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec);
            let pending = payload
                .get("pending")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec);
            Ok(Value::Array(requeue_failed(path, batch, pending)))
        }
        "ks_raw_enabled" => {
            let pk = payload.get("pk").and_then(Value::as_str).unwrap_or("");
            let stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let overrides = payload
                .get("overrides")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Bool(raw_enabled(pk, stats, overrides)))
        }
        "ks_credential_auto_disabled" => {
            let entry = payload.get("entry").and_then(Value::as_object);
            Ok(Value::Bool(credential_auto_disabled(entry)))
        }
        "ks_rank_last_resort" => {
            let entry = payload.get("entry").and_then(Value::as_object);
            let r = rank_for_last_resort(entry);
            Ok(json!([
                r.not_exhausted,
                r.success_rate,
                r.success,
                r.neg_consecutive_429,
                r.neg_failure,
            ]))
        }
        "ks_pick_last_resort" => {
            let siblings = extract_siblings(payload);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let overrides = payload
                .get("overrides")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(pick_last_resort(&siblings, model, stats, overrides)
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "ks_is_last_resort" => {
            let pk = payload.get("pk").and_then(Value::as_str).unwrap_or("");
            let siblings = extract_siblings(payload);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let overrides = payload
                .get("overrides")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Bool(is_last_resort(
                pk, &siblings, model, stats, overrides,
            )))
        }
        "ks_is_key_enabled" => {
            let pk = payload.get("pk").and_then(Value::as_str).unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let strict = payload
                .get("strict")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let siblings = extract_siblings(payload);
            let stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let overrides = payload
                .get("overrides")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let (enabled, promoted) =
                eval_is_key_enabled(pk, model, strict, &siblings, stats, overrides);
            Ok(json!({
                "enabled": enabled,
                "promoted_last_resort": promoted,
            }))
        }
        "ks_is_key_refused" => {
            let entry = payload.get("entry").and_then(Value::as_object);
            let override_val = payload.get("override").filter(|v| !v.is_null());
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let honor_override = payload
                .get("honor_override")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Bool(eval_is_key_refused(
                entry,
                override_val,
                model,
                honor_override,
            )))
        }
        "ks_probe_due" => {
            let entry = payload.get("entry").and_then(Value::as_object);
            let override_val = payload.get("override").filter(|v| !v.is_null());
            Ok(Value::Bool(eval_probe_due(entry, override_val)))
        }
        "ks_project_today_stats" => project_today_stats_op(payload),
        "ks_project_all_stats" => project_all_stats_op(payload),
        "ks_recovery_admission" => recovery_admission_op(payload),
        "ks_probe_flight_key" => probe_flight_key_op(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown key_stats op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, payload: Value) -> CoreUtilsResult<Value> {
        let mut state = RpcState::new();
        dispatch(&mut state, op, &payload)
    }

    #[test]
    fn op_names_all_prefixed_and_dispatched() {
        for &op in OP_NAMES {
            assert!(op.starts_with("ks_"), "op must start with ks_: {op}");
            let res = call(op, json!({}));
            assert!(res.is_ok(), "op {op} failed on empty payload: {res:?}");
        }
        let err = call("ks_nonexistent", json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn pair_key_and_telemetry_path() {
        assert_eq!(
            call("ks_pair_key", json!({"provider_id": "", "key_name": "k1"})).unwrap(),
            json!("default::k1")
        );
        assert_eq!(
            call(
                "ks_pair_key",
                json!({"provider_id": "owner:1:p", "key_name": "cred"})
            )
            .unwrap(),
            json!("owner:1:p::cred")
        );
        assert_eq!(
            call("ks_telemetry_path", json!({"path": "/tmp/key_stats.json"})).unwrap(),
            json!("/tmp/key_stats.telemetry.json")
        );
        assert_eq!(
            call("ks_telemetry_path", json!({"path": "/tmp/custom"})).unwrap(),
            json!("/tmp/custom.telemetry.json")
        );
    }

    #[test]
    fn normalise_validation_and_rollover_carry() {
        // Malformed root
        let err = call(
            "ks_normalise_document",
            json!({"raw": [1, 2], "today": "2026-11-12"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "JsonStoreReadError");

        // Invalid counter object
        let err = call(
            "ks_normalise_document",
            json!({
                "raw": {
                    "day": "2026-11-12",
                    "stats": {"p::k": {"success": {"bad": 1}}},
                    "overrides": {}
                },
                "today": "2026-11-12"
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "JsonStoreReadError");

        // Negative counter
        let err = call(
            "ks_normalise_document",
            json!({
                "raw": {
                    "day": "2026-11-12",
                    "stats": {"p::k": {"failure": -3}},
                    "overrides": {}
                },
                "today": "2026-11-12"
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "JsonStoreReadError");

        // String numeric counter coercion + day rollover carrying key-wide 402 & managed model stop
        let res = call(
            "ks_normalise_document",
            json!({
                "raw": {
                    "day": "2026-11-12",
                    "stats": {
                        "p::k1": {
                            "success": "4",
                            "exhausted": true,
                            "exhausted_at": 1700000000.0,
                            "last_error": "HTTP 402",
                            "exhausted_models": {"m-managed": "quota", "m-legacy": "quota"},
                            "quota_recovery": {
                                "": {"receipt": "r0"},
                                "m-managed": {"receipt": "r1", "retry_at": 1700018000.0, "provider_named": true, "step": 0}
                            }
                        }
                    },
                    "overrides": {"p::k1": true}
                },
                "today": "2026-11-13"
            }),
        )
        .unwrap();
        let entry = &res["document"]["stats"]["p::k1"];
        assert_eq!(entry["success"], json!(0));
        assert_eq!(entry["exhausted"], json!(true));
        assert_eq!(entry["probe_due"], json!(true));
        assert_eq!(entry["last_error"], json!("HTTP 402"));
        assert_eq!(entry["exhausted_models"], json!({"m-managed": "quota"}));
        assert!(entry["quota_recovery"].get("").is_some());
        assert!(entry["quota_recovery"].get("m-managed").is_some());
        assert_eq!(res["document"]["overrides"], json!({"p::k1": true}));
    }

    #[test]
    fn fold_namespaces_merges_and_moves_identically() {
        let res = call(
            "ks_fold_namespaces",
            json!({
                "stats": {
                    "gw::gw_key_0": {
                        "success": 10, "failure": 2, "credential_failures": 2,
                        "rate_limited": 1, "consecutive_429": 4, "last_error": "",
                        "exhausted": false, "exhausted_models": {"m1": "acct"}
                    },
                    "gw_anthropic::gw_anthropic_key_0": {
                        "success": 3, "failure": 1, "credential_failures": 3,
                        "rate_limited": 5, "consecutive_429": 2, "last_error": "HTTP 429 storm",
                        "last_credential_error": "API key revoked",
                        "exhausted": true, "exhausted_at": 1234.5, "probe_due": true,
                        "exhausted_models": {"m1": "face", "m2": "face2"}
                    },
                    "gw_anthropic::gw_anthropic_key_1": {
                        "success": 7, "exhausted": true
                    }
                },
                "overrides": {
                    "gw::gw_key_0": false,
                    "gw_anthropic::gw_anthropic_key_0": true,
                    "gw_anthropic::gw_anthropic_key_1": true
                },
                "mapping": {"gw_anthropic": "gw"}
            }),
        )
        .unwrap();
        assert_eq!(res["changed"], json!(true));
        let k0 = &res["stats"]["gw::gw_key_0"];
        assert_eq!(k0["success"], json!(13));
        assert_eq!(k0["failure"], json!(3));
        assert_eq!(k0["credential_failures"], json!(5));
        assert_eq!(k0["rate_limited"], json!(6));
        assert_eq!(k0["consecutive_429"], json!(4));
        assert_eq!(k0["exhausted"], json!(true));
        assert_eq!(k0["probe_due"], json!(true));
        assert_eq!(k0["exhausted_at"], json!(1234.5));
        assert_eq!(k0["exhausted_models"], json!({"m1": "acct", "m2": "face2"}));
        assert_eq!(k0["last_error"], json!("HTTP 429 storm"));
        assert_eq!(k0["last_credential_error"], json!("API key revoked"));
        assert_eq!(
            res["stats"]["gw::gw_key_1"],
            json!({"success": 7, "exhausted": true})
        );
        assert_eq!(
            res["overrides"],
            json!({"gw::gw_key_0": false, "gw::gw_key_1": true})
        );
    }

    #[test]
    fn enable_precedence_and_last_resort_guard() {
        // Key-wide 402 wins over manual ON; per-model legacy stop honors manual ON outside strict
        let stats = json!({
            "p::dead": {"exhausted": true},
            "p::model_dead": {"exhausted_models": {"m1": "insufficient_quota"}},
            "p::cred_a": {"success": 0, "failure": 5, "credential_failures": 5},
            "p::cred_b": {"success": 1, "failure": 5, "credential_failures": 5}
        });
        let overrides = json!({"p::dead": true, "p::model_dead": true});

        let r1 = call(
            "ks_is_key_enabled",
            json!({
                "pk": "p::dead", "model": "m1", "strict": false,
                "siblings": ["p::dead"], "stats": stats, "overrides": overrides
            }),
        )
        .unwrap();
        assert_eq!(r1["enabled"], json!(false));

        let r2 = call(
            "ks_is_key_enabled",
            json!({
                "pk": "p::model_dead", "model": "m1", "strict": false,
                "siblings": ["p::model_dead"], "stats": stats, "overrides": overrides
            }),
        )
        .unwrap();
        assert_eq!(r2["enabled"], json!(true));

        let r3 = call(
            "ks_is_key_enabled",
            json!({
                "pk": "p::model_dead", "model": "m1", "strict": true,
                "siblings": ["p::model_dead"], "stats": stats, "overrides": overrides
            }),
        )
        .unwrap();
        assert_eq!(r3["enabled"], json!(false));

        // Credential-health disable promotes healthiest sibling as last resort
        let r4 = call(
            "ks_is_key_enabled",
            json!({
                "pk": "p::cred_b", "model": "", "strict": false,
                "siblings": ["p::cred_a", "p::cred_b"], "stats": stats, "overrides": {}
            }),
        )
        .unwrap();
        assert_eq!(r4["enabled"], json!(true));
        assert_eq!(r4["promoted_last_resort"], json!(true));

        let r5 = call(
            "ks_is_key_enabled",
            json!({
                "pk": "p::cred_a", "model": "", "strict": false,
                "siblings": ["p::cred_a", "p::cred_b"], "stats": stats, "overrides": {}
            }),
        )
        .unwrap();
        assert_eq!(r5["enabled"], json!(false));
    }

    #[test]
    fn commit_batch_splits_decision_vs_telemetry_writes() {
        // First write on missing raw -> decision write, generation 1
        let c1 = call(
            "ks_commit_batch",
            json!({
                "today": "2026-11-12",
                "raw": null,
                "telemetry_text": null,
                "fold_map": {},
                "batch": [{
                    "kind": "decision", "op": "set_override", "path": "/p",
                    "day": "2026-11-12", "day_scoped": false,
                    "pk": "p::k", "enabled": false
                }]
            }),
        )
        .unwrap();
        assert_eq!(c1["write_kind"], json!("decision"));
        assert_eq!(c1["document"]["generation"], json!(1));
        assert_eq!(c1["document"]["overrides"]["p::k"], json!(false));

        // Telemetry-only batch on existing doc -> telemetry write, generation unchanged
        let c2 = call(
            "ks_commit_batch",
            json!({
                "today": "2026-11-12",
                "raw": c1["document"],
                "telemetry_text": null,
                "fold_map": {},
                "batch": [{
                    "kind": "telemetry", "path": "/p", "day": "2026-11-12",
                    "by_key": {"p::k": {"success": 3, "streak_reset": true}}
                }]
            }),
        )
        .unwrap();
        assert_eq!(c2["write_kind"], json!("telemetry"));
        assert_eq!(c2["write_payload"]["base"], json!(1));
        assert_eq!(c2["write_payload"]["stats"]["p::k"]["success"], json!(3));
    }

    #[test]
    fn requeue_failed_coalesces_adjacent_telemetry_in_order() {
        let batch = json!([{
            "kind": "telemetry", "path": "/a", "day": "2026-11-12",
            "by_key": {"p::k": {"success": 1, "streak_reset": true, "streak_add": 0}}
        }]);
        let pending = json!([
            {
                "kind": "telemetry", "path": "/a", "day": "2026-11-12",
                "by_key": {"p::k": {"success": 1, "rate_limited": 1, "streak_reset": true, "streak_add": 1}}
            },
            {
                "kind": "telemetry", "path": "/b", "day": "2026-11-12",
                "by_key": {"other::k": {"success": 2}}
            }
        ]);
        let merged = call(
            "ks_requeue_failed",
            json!({"path": "/a", "batch": batch, "pending": pending}),
        )
        .unwrap();
        let arr = merged.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["path"], json!("/a"));
        assert_eq!(arr[0]["by_key"]["p::k"]["success"], json!(2));
        assert_eq!(arr[0]["by_key"]["p::k"]["rate_limited"], json!(1));
        assert_eq!(arr[0]["by_key"]["p::k"]["streak_add"], json!(1));
        assert_eq!(arr[1]["path"], json!("/b"));
    }

    #[test]
    fn recovery_admission_finish_and_flight_key() {
        let adm = call(
            "ks_recovery_admission",
            json!({
                "pk": "p::k",
                "model": "m1",
                "entry": {
                    "exhausted": true,
                    "exhausted_at": 100.0,
                    "exhausted_models": {"m1": "quota"},
                    "quota_recovery": {
                        "": {"receipt": "r-key", "retry_at": 200.0, "provider_named": true, "step": 1},
                        "m1": {"receipt": "r-mod", "retry_at": 300.0, "provider_named": false, "step": 2}
                    }
                },
                "overrides": {}
            }),
        )
        .unwrap();
        assert_eq!(adm["allowed"], json!(true));
        let stops = adm["stops"].as_array().unwrap();
        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0]["receipt"], json!("r-key"));
        assert_eq!(stops[1]["receipt"], json!("r-mod"));

        // Matching probe clears both stops
        let cleared = call(
            "ks_apply_decision",
            json!({
                "item": {
                    "kind": "decision", "op": "finish_billing_probe",
                    "pk": "p::k", "stops": stops
                },
                "stats": {
                    "p::k": {
                        "exhausted": true, "exhausted_at": 100.0, "probe_due": true,
                        "exhausted_models": {"m1": "quota"},
                        "quota_recovery": {
                            "": {"receipt": "r-key", "retry_at": 200.0, "provider_named": true, "step": 1},
                            "m1": {"receipt": "r-mod", "retry_at": 300.0, "provider_named": false, "step": 2}
                        }
                    }
                },
                "overrides": {}
            }),
        )
        .unwrap();
        assert_eq!(cleared["stats"]["p::k"]["exhausted"], json!(false));
        assert_eq!(cleared["stats"]["p::k"]["exhausted_models"], json!({}));

        // Probe flight key is deterministic 24-hex SHA-256 of compact ASCII JSON
        let k1 = call(
            "ks_probe_flight_key",
            json!({"identity": [1, null, "owner:1:p", "cred", "key"]}),
        )
        .unwrap();
        let s1 = k1.as_str().unwrap();
        assert_eq!(s1.len(), 24);
        assert!(s1.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
