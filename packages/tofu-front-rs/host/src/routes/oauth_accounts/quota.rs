//! Owner-scoped reasons for missing provider plan meters.

use crate::routes::now_seconds;
use serde_json::{json, Map, Value};
use tofu_mcp_and_tooling::provider::usage::op_unreadable_plan_summary;
use tofu_oauth::accounts::{connected_plan_targets, plan_account_rows, plan_credentials};

pub(super) fn project(document: &Value, plan_ids: &[String]) -> Value {
    let account_rows = document["subscription_accounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut quotas = Map::new();
    for provider in connected_plan_targets(document, plan_ids) {
        let accounts = plan_account_rows(document, &provider, account_rows);
        let enabled: Vec<_> = accounts
            .iter()
            .filter(|account| account["status"] == "authorized")
            .collect();
        let ids: Vec<&str> = enabled
            .iter()
            .filter_map(|account| account["account_id"].as_str())
            .collect();
        let default = enabled
            .iter()
            .find(|account| account["is_default"] == true)
            .and_then(|account| account["account_id"].as_str())
            .unwrap_or_default();
        let mut input = json!({
            "provider_id": provider,
            "account_ids": ids,
            "default_account_id": default,
        });
        if matches!(provider.as_str(), "opencode_go" | "command_code")
            && !plan_credentials(document, &provider)
                .iter()
                .any(|credential| {
                    credential["enabled"] != false
                        && credential["secret_reference"]
                            .as_str()
                            .is_some_and(|reference| !reference.trim().is_empty())
                })
        {
            input["reason"] = json!("credential_unavailable");
        }
        let summary = op_unreadable_plan_summary(&input)
            .expect("plan quota summary accepts a projected account list");
        quotas.insert(provider, summary);
    }
    json!({"status":"ok", "readAt":now_seconds() as i64, "planQuotas":quotas})
}
