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
    use serde_json::{json, Map};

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

        let (enabled, _) =
            eval_is_key_enabled("p::cred_a", "", false, &siblings, stats, &empty);
        assert!(!enabled);
    }
}
