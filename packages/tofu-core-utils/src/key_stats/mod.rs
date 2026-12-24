//! Pure-Rust `key_stats` domain module.
//!
//! Owns key enablement / billing-stop precedence, last-resort selection,
//! and fleet-wide stats projection.

mod enable;
mod model;
mod query;

pub use enable::eval_is_key_enabled;
pub use query::project_all_stats_op as project_all_stats;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map, Value};

    #[test]
    fn pair_key_and_telemetry_path() {
        assert_eq!(model::pair_key("", "k1"), "default::k1");
        assert_eq!(model::pair_key("owner:1:p", "cred"), "owner:1:p::cred");
        assert_eq!(
            model::telemetry_path("/tmp/key_stats.json"),
            "/tmp/key_stats.telemetry.json"
        );
        assert_eq!(
            model::telemetry_path("/tmp/custom"),
            "/tmp/custom.telemetry.json"
        );
    }

    #[test]
    fn enable_precedence_and_last_resort_guard() {
        // Key-wide 402 wins over manual ON; per-model legacy stop honors manual ON outside strict
        let stats_val = json!({
            "p::dead": {"exhausted": true},
            "p::model_dead": {"exhausted_models": {"m1": "insufficient_quota"}},
            "p::cred_a": {"success": 0, "failure": 5, "credential_failures": 5},
            "p::cred_b": {"success": 1, "failure": 5, "credential_failures": 5}
        });
        let overrides_val = json!({"p::dead": true, "p::model_dead": true});
        let stats = stats_val.as_object().unwrap();
        let overrides = overrides_val.as_object().unwrap();
        let empty = Map::new();

        let (enabled, _) = eval_is_key_enabled(
            "p::dead",
            "m1",
            false,
            &["p::dead".to_owned()],
            stats,
            overrides,
        );
        assert!(!enabled);

        let (enabled, _) = eval_is_key_enabled(
            "p::model_dead",
            "m1",
            false,
            &["p::model_dead".to_owned()],
            stats,
            overrides,
        );
        assert!(enabled);

        let (enabled, _) = eval_is_key_enabled(
            "p::model_dead",
            "m1",
            true,
            &["p::model_dead".to_owned()],
            stats,
            overrides,
        );
        assert!(!enabled);

        // Credential-health disable promotes healthiest sibling as last resort
        let siblings = vec!["p::cred_a".to_owned(), "p::cred_b".to_owned()];
        let (enabled, promoted) =
            eval_is_key_enabled("p::cred_b", "", false, &siblings, stats, &empty);
        assert!(enabled);
        assert!(promoted);

        let (enabled, _) = eval_is_key_enabled("p::cred_a", "", false, &siblings, stats, &empty);
        assert!(!enabled);

        // Explicit false override prevents last-resort promotion even if all siblings are bad
        let block_override_val = json!({"p::cred_b": false});
        let block_override = block_override_val.as_object().unwrap();
        let (enabled, promoted) =
            eval_is_key_enabled("p::cred_b", "", false, &siblings, stats, block_override);
        assert!(!enabled);
        assert!(!promoted);
        // cred_a now wins last-resort since cred_b is explicitly overridden off
        let (enabled, promoted) =
            eval_is_key_enabled("p::cred_a", "", false, &siblings, stats, block_override);
        assert!(enabled);
        assert!(promoted);
    }

    #[test]
    fn project_all_stats_and_entry_row_cover_overrides_last_resort_and_error_precedence() {
        let payload = json!({
            "day": "2026-12-13",
            "stats": {
                "openai::k_ok": {
                    "success": 9,
                    "failure": 1,
                    "rate_limited": 2,
                    "consecutive_429": 1,
                    "gateway_errors": 0,
                    "last_error": "transient 429",
                },
                "openai::k_cred_bad": {
                    "success": 0,
                    "failure": 5,
                    "credential_failures": 5,
                    "last_credential_error": "invalid_api_key",
                    "last_error": "generic err",
                },
                "openai::k_cred_worse": {
                    "success": 0,
                    "failure": 6,
                    "credential_failures": 6,
                    "last_credential_error": "revoked",
                },
                "anthropic::k_exhausted": {
                    "success": 4,
                    "failure": 1,
                    "exhausted": true,
                    "exhausted_at": "2026-12-13T10:00:00Z",
                    "last_error": "credit_balance_too_low",
                    "exhausted_models": {"claude-opus-4": "billing"},
                },
            },
            "overrides": {
                "openai::k_override_only": false,
                "anthropic::k_exhausted": true,
            },
            "siblings_by_provider": {
                "openai": ["openai::k_cred_bad", "openai::k_cred_worse"],
                "anthropic": ["anthropic::k_exhausted"],
            }
        });

        let projected = project_all_stats(&payload).unwrap();
        assert_eq!(projected["day"], "2026-12-13");
        let keys = projected["keys"].as_object().unwrap();

        let ok_row = &keys["openai::k_ok"];
        assert_eq!(ok_row["total"], 10);
        assert_eq!(ok_row["success_rate"], 0.9);
        assert_eq!(ok_row["enabled"], true);
        assert_eq!(ok_row["auto_disabled"], false);
        assert_eq!(ok_row["last_error"], "transient 429");
        assert_eq!(ok_row["exhausted_at"], Value::Null);

        // Auto-disabled non-exhausted key surfaces last_credential_error
        let bad_row = &keys["openai::k_cred_bad"];
        assert_eq!(bad_row["auto_disabled"], true);
        assert_eq!(bad_row["last_error"], "invalid_api_key");
        assert_eq!(bad_row["last_resort"], true);
        assert_eq!(bad_row["enabled"], true);

        let worse_row = &keys["openai::k_cred_worse"];
        assert_eq!(worse_row["auto_disabled"], true);
        assert_eq!(worse_row["last_resort"], false);
        assert_eq!(worse_row["enabled"], false);

        // Exhausted key stays disabled despite manual override=true and keeps exhausted_at
        let exh_row = &keys["anthropic::k_exhausted"];
        assert_eq!(exh_row["exhausted"], true);
        assert_eq!(exh_row["enabled"], false);
        assert_eq!(exh_row["exhausted_at"], "2026-12-13T10:00:00Z");
        assert_eq!(exh_row["last_error"], "credit_balance_too_low");
        assert_eq!(exh_row["exhausted_models"]["claude-opus-4"], "billing");

        // Override-only key appears in output with null success_rate and enabled=false
        let ov_row = &keys["openai::k_override_only"];
        assert_eq!(ov_row["total"], 0);
        assert_eq!(ov_row["success_rate"], Value::Null);
        assert_eq!(ov_row["override"], false);
        assert_eq!(ov_row["enabled"], false);

        // Direct project_entry_row with include_day populates day field
        let with_day = query::project_entry_row(
            "openai::k_ok",
            payload["stats"].as_object().unwrap(),
            payload["overrides"].as_object().unwrap(),
            &[],
            Some("2026-12-13"),
        );
        assert_eq!(with_day["day"], "2026-12-13");
    }
}
