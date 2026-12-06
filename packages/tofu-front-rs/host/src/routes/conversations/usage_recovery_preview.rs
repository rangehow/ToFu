//! Classify a saved Usage Recovery source without dispatching an execution.
use serde_json::{Map, Value};
use std::sync::OnceLock;
use tofu_conversation_sync::{
    schema_validation::CompiledSchemaSet,
    usage_recovery::{prepare_recovery_base, scan_operations_confirmed},
};

struct RecoveryContract {
    schemas: CompiledSchemaSet,
    budget: Map<String, Value>,
}

fn recovery_contract() -> &'static RecoveryContract {
    static CONTRACT: OnceLock<RecoveryContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let contract: Value = serde_yaml::from_str(include_str!(
            "../../../../../../contracts/conversation_sync_v3.yaml"
        ))
        .expect("valid conversation sync contract");
        let schemas = contract["components"]["schemas"]
            .as_object()
            .expect("conversation sync schemas");
        let budget = schemas["UsageRecoveryBudget"]["properties"]
            .as_object()
            .expect("UsageRecoveryBudget properties")
            .clone();
        RecoveryContract {
            schemas: CompiledSchemaSet::compile(schemas),
            budget,
        }
    })
}

pub(super) fn blocked_reason(
    conversation_id: &str,
    turn_id: &str,
    source: &Map<String, Value>,
    attempt: &Map<String, Value>,
) -> (&'static str, Map<String, Value>) {
    let contract = recovery_contract();
    let base = prepare_recovery_base(source, attempt, conversation_id, turn_id, &contract.budget);
    let reason = match base["preliminaryReason"].as_str() {
        Some("not_applicable") => "not_applicable",
        Some("check_operations")
            if source
                .get("projection")
                .and_then(Value::as_object)
                .is_none_or(|projection| {
                    scan_operations_confirmed(projection, Some(&contract.schemas))["status"]
                        != "confirmed"
                }) =>
        {
            "operation_unconfirmed"
        }
        // Even with confirmed effects, the exact-budget and confirmed dispatch
        // owners must be available before the browser can act on a ready preview.
        _ => "configuration_unavailable",
    };
    let budget = base["budget"]
        .as_object()
        .cloned()
        .expect("recovery budget");
    (reason, budget)
}
