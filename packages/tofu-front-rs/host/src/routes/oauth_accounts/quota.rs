//! Provider plan & OAuth meters bound to the exact owned routing revision.

use crate::auth::AuthContext;
use crate::routes::fernet::open_bound_secret;
use crate::routes::oauth_live_quota;
use crate::routes::plan_quota_network::{
    PlanQuotaEndpoint, PlanQuotaFailure, PlanQuotaKey, PlanQuotaNetwork, ReadPlanKey,
};
use crate::routes::{now_seconds, NativeRoutes};
use serde_json::{json, Map, Value};
use tofu_model_routing::envelope::decode_credential_secret;
use tofu_oauth::accounts::{connected_plan_targets, plan_account_rows, plan_credentials};
use tofu_oauth::plan_usage::{
    op_command_code_org_id, op_command_code_status_reason, op_parse_command_code_usage,
    op_parse_glm_coding_usage, op_parse_kimi_usage, op_parse_opencode_go_usage,
    op_summarize_plan_usage, op_unreadable_plan_summary,
};

pub(super) async fn project(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    tenant: &str,
    revision: i64,
    document: &Value,
    plan_ids: &[String],
) -> Value {
    let account_rows = document["subscription_accounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let doc_obj = document.as_object();

    let (plan_entries, kimi_entry, codex_entry, claude_entry) = tokio::join!(
        project_plan_targets(
            routes,
            owner,
            tenant,
            revision,
            document,
            account_rows,
            plan_ids
        ),
        project_kimi_code(routes, owner, tenant, revision, document, account_rows),
        project_live_oauth(routes, principal, owner, "codex", doc_obj, account_rows),
        project_live_oauth(routes, principal, owner, "claude", doc_obj, account_rows),
    );

    let mut quotas = plan_entries;
    if let Some(summary) = kimi_entry {
        quotas.insert("kimi".to_owned(), summary);
    }
    if let Some(summary) = codex_entry {
        quotas.insert("codex".to_owned(), summary);
    }
    if let Some(summary) = claude_entry {
        quotas.insert("claude".to_owned(), summary);
    }
    json!({"status":"ok", "readAt":now_seconds() as i64, "planQuotas":quotas})
}

async fn project_live_oauth(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    provider: &str,
    doc_obj: Option<&Map<String, Value>>,
    account_rows: &[Value],
) -> Option<Value> {
    routes.plan_quota_network.as_ref()?;
    let matching_rows: Vec<&Map<String, Value>> = account_rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("provider").and_then(Value::as_str) == Some(provider)
                && !matches!(
                    row.get("method").and_then(Value::as_str).unwrap_or(""),
                    "api_key" | "api_credit"
                )
                && row
                    .get("account_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        })
        .collect();

    if matching_rows.is_empty() {
        let result =
            oauth_live_quota::refresh_live_oauth_quota(routes, owner, principal, provider, doc_obj)
                .await;
        return match result {
            Ok(entry) => Some(entry.plan_quota),
            Err(PlanQuotaFailure::CredentialUnavailable) => None,
            Err(error) => Some(unavailable(&reason(error))),
        };
    }

    // Fetch each linked OAuth account's real upstream quota independently in parallel
    // so multi-account pools surface exact per-account remaining headroom and resets.
    let fetches: Vec<_> = matching_rows
        .iter()
        .map(|row| async move {
            let id = row["account_id"].as_str().unwrap_or("").to_owned();
            let is_default = row.get("is_default").and_then(Value::as_bool) == Some(true);
            let res = oauth_live_quota::refresh_live_oauth_quota_for_account(
                routes, owner, principal, provider, row, doc_obj,
            )
            .await;
            (id, is_default, res)
        })
        .collect();
    let results = futures_util::future::join_all(fetches).await;

    let mut accounts_map = Map::new();
    let mut default_id = String::new();
    let mut any_credential = false;
    for (id, is_default, res) in results {
        if is_default {
            default_id = id.clone();
        }
        match res {
            Ok(entry) => {
                any_credential = true;
                accounts_map.insert(id, entry.plan_quota);
            }
            Err(PlanQuotaFailure::CredentialUnavailable) => {
                accounts_map.insert(id, unavailable("credential_unavailable"));
            }
            Err(error) => {
                any_credential = true;
                accounts_map.insert(id, unavailable(&reason(error)));
            }
        }
    }
    if !any_credential {
        return None;
    }
    if default_id.is_empty() {
        if let Some(first_id) = accounts_map.keys().next() {
            default_id = first_id.clone();
        }
    }
    let all_unavailable = accounts_map
        .values()
        .all(|reading| reading["status"] == "unavailable");
    let mut summary = if all_unavailable {
        accounts_map
            .get(&default_id)
            .or_else(|| accounts_map.values().next())
            .cloned()
            .unwrap_or_else(|| unavailable("unavailable"))
    } else {
        let input = json!({
            "accounts": accounts_map,
            "default_account_id": default_id,
            "now": now_seconds() as i64,
        });
        op_summarize_plan_usage(&input).unwrap_or_else(|_| {
            accounts_map
                .get(&default_id)
                .or_else(|| accounts_map.values().next())
                .cloned()
                .unwrap_or_else(|| unavailable("unavailable"))
        })
    };
    if summary.get("accounts").is_none() {
        summary["accounts"] = Value::Object(accounts_map);
        if !default_id.is_empty() {
            summary["default_account_id"] = json!(default_id);
        }
    }
    Some(summary)
}

async fn project_kimi_code(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    revision: i64,
    document: &Value,
    account_rows: &[Value],
) -> Option<Value> {
    let accounts = plan_account_rows(document, "kimi_code", account_rows);
    let enabled: Vec<_> = accounts
        .iter()
        .filter(|account| account["status"] == "authorized")
        .collect();
    if enabled.is_empty() {
        return None;
    }
    let network = routes.plan_quota_network.as_deref()?;
    let default = enabled
        .iter()
        .find(|account| account["is_default"] == true)
        .and_then(|account| account["account_id"].as_str())
        .unwrap_or_default();
    let mut readings = Map::new();
    for account in enabled {
        let (Some(id), Some(credential_id)) = (
            account["account_id"].as_str(),
            account["credential_id"].as_str(),
        ) else {
            continue;
        };
        let authorize = || -> PlanQuotaKey<'_> {
            Box::pin(resolve_key(
                routes,
                owner,
                tenant,
                revision,
                "kimi_code",
                credential_id,
            ))
        };
        let reading = match read_account(network, owner as u64, "kimi_code", &authorize).await {
            Ok(reading) => reading,
            Err(error) => unavailable(&reason(error)),
        };
        readings.insert(id.to_owned(), reading);
    }
    if readings.is_empty() {
        return None;
    }
    let all_unavailable = readings
        .values()
        .all(|reading| reading["status"] == "unavailable");
    let mut summary = if all_unavailable {
        let r = readings
            .values()
            .next()
            .and_then(|reading| reading["reason"].as_str())
            .unwrap_or("credential_unavailable");
        unavailable(r)
    } else {
        let input = json!({
            "accounts": readings,
            "default_account_id": default,
            "now": now_seconds() as i64,
        });
        op_summarize_plan_usage(&input).unwrap_or_else(|_| unavailable("shape_drift"))
    };
    if summary.get("accounts").is_none() {
        summary["accounts"] = Value::Object(readings);
        if !default.is_empty() {
            summary["default_account_id"] = json!(default);
        }
    }
    Some(summary)
}

async fn project_plan_targets(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    revision: i64,
    document: &Value,
    account_rows: &[Value],
    plan_ids: &[String],
) -> Map<String, Value> {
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
        let base_input = json!({
            "provider_id": provider,
            "account_ids": ids,
            "default_account_id": default,
        });

        let native = matches!(
            provider.as_str(),
            "opencode_go" | "command_code" | "glm_coding_plan"
        );
        let summary = match &routes.plan_quota_network {
            Some(network) if native && !enabled.is_empty() => {
                let mut readings = Map::new();
                for account in enabled {
                    let (Some(id), Some(credential_id)) = (
                        account["account_id"].as_str(),
                        account["credential_id"].as_str(),
                    ) else {
                        continue;
                    };
                    let authorize = || -> PlanQuotaKey<'_> {
                        Box::pin(resolve_key(
                            routes,
                            owner,
                            tenant,
                            revision,
                            &provider,
                            credential_id,
                        ))
                    };
                    let reading =
                        match read_account(network.as_ref(), owner as u64, &provider, &authorize)
                            .await
                        {
                            Ok(reading) => reading,
                            Err(error) => unavailable(&reason(error)),
                        };
                    readings.insert(id.to_owned(), reading);
                }
                let input = json!({
                    "accounts":readings, "default_account_id":default, "now":now_seconds() as i64,
                });
                let all_unavailable = readings
                    .values()
                    .all(|reading| reading["status"] == "unavailable");
                let mut summary = if all_unavailable {
                    let reason = readings
                        .values()
                        .next()
                        .and_then(|reading| reading["reason"].as_str())
                        .unwrap_or("credential_unavailable");
                    unavailable(reason)
                } else {
                    op_summarize_plan_usage(&input).unwrap_or_else(|_| unavailable("shape_drift"))
                };
                if summary.get("accounts").is_none() {
                    summary["accounts"] = Value::Object(readings);
                    if !default.is_empty() {
                        summary["default_account_id"] = json!(default);
                    }
                }
                summary
            }
            _ => {
                let mut input = base_input;
                if native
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
                op_unreadable_plan_summary(&input).unwrap_or_else(|_| unavailable("shape_drift"))
            }
        };
        quotas.insert(provider, summary);
    }
    quotas
}

async fn resolve_key(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    revision: i64,
    provider: &str,
    credential_id: &str,
) -> Option<String> {
    let payload = Map::from_iter([
        ("owner_user_id".to_owned(), json!(owner)),
        ("tenant_id".to_owned(), json!(tenant)),
    ]);
    let current = routes
        .query("model_routing.get", payload.clone())
        .await
        .ok()?;
    if current["revision"] != revision {
        return None;
    }
    let credential = plan_credentials(&current["document"], provider)
        .into_iter()
        .find(|credential| {
            credential["credential_id"] == credential_id
                && credential["enabled"] != false
                && credential["kind"]
                    .as_str()
                    .is_none_or(|kind| kind == "api_key")
        })?;
    let reference = credential["secret_reference"].as_str()?.trim();
    if reference.is_empty() || reference.starts_with("oauth_") {
        return None;
    }
    let mut secret_payload = payload.clone();
    secret_payload.insert("secret_reference".to_owned(), json!(reference));
    let secret = routes
        .query("model_routing.secret.get", secret_payload)
        .await
        .ok()?;
    let ciphertext = secret["ciphertext"].as_str()?.to_owned();
    let reference = reference.to_owned();
    let config_dir = routes.config_dir();
    let plaintext = crate::spawn_blocking(move || {
        open_bound_secret(
            &config_dir,
            &ciphertext,
            super::super::providers::MODEL_ROUTING_SECRET_PURPOSE,
            owner,
            &reference,
        )
    })
    .await
    .ok()?
    .ok()?;
    let (key, _, _) = decode_credential_secret(&plaintext, "api_key").ok()?;
    if key.trim().is_empty()
        || routes.query("model_routing.get", payload).await.ok()?["revision"] != revision
    {
        return None;
    }
    Some(key)
}

async fn read_account<'key>(
    network: &dyn PlanQuotaNetwork,
    owner: u64,
    provider: &str,
    authorize: &ReadPlanKey<'key>,
) -> Result<Value, PlanQuotaFailure> {
    let body = match provider {
        "opencode_go" => {
            network
                .fetch(owner, PlanQuotaEndpoint::OpenCodeGo, authorize)
                .await?
        }
        "kimi_code" => {
            network
                .fetch(owner, PlanQuotaEndpoint::KimiUsage, authorize)
                .await?
        }
        "glm_coding_plan" => {
            network
                .fetch(owner, PlanQuotaEndpoint::GlmCodingUsage, authorize)
                .await?
        }
        _ => {
            let identity = network
                .fetch(owner, PlanQuotaEndpoint::CommandCodeIdentity, authorize)
                .await?;
            let organization = op_command_code_org_id(&json!({"payload":identity}))
                .map_err(|_| PlanQuotaFailure::InvalidResponse)?;
            let endpoint = PlanQuotaEndpoint::CommandCodeCredits {
                organization: organization.as_str().filter(|value| !value.is_empty()),
            };
            network.fetch(owner, endpoint, authorize).await?
        }
    };
    let input = json!({"payload":body, "now":now_seconds()});
    let mut reading = match provider {
        "opencode_go" => op_parse_opencode_go_usage(&input),
        "kimi_code" => op_parse_kimi_usage(&input),
        "glm_coding_plan" => op_parse_glm_coding_usage(&input),
        _ => op_parse_command_code_usage(&input),
    }
    .map_err(|_| PlanQuotaFailure::InvalidResponse)?;
    if !reading.is_object() {
        return Err(PlanQuotaFailure::InvalidResponse);
    }
    reading["status"] = json!("ok");
    Ok(reading)
}

fn unavailable(reason: &str) -> Value {
    json!({"source":"provider_api", "status":"unavailable", "reason":reason})
}

fn reason(error: PlanQuotaFailure) -> String {
    match error {
        PlanQuotaFailure::CredentialUnavailable => "credential_unavailable".to_owned(),
        PlanQuotaFailure::NetworkFailed => "network_failed".to_owned(),
        PlanQuotaFailure::ResponseTooLarge => "response_too_large".to_owned(),
        PlanQuotaFailure::InvalidResponse => "shape_drift".to_owned(),
        PlanQuotaFailure::Http(status) => {
            op_command_code_status_reason(&json!({"status":status.as_u16()}))
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("http_{}", status.as_u16()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::plan_quota_network::PlanQuotaResult;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fixture {
        calls: Mutex<Vec<&'static str>>,
    }

    impl PlanQuotaNetwork for Fixture {
        fn fetch<'a, 'key: 'a>(
            &'a self,
            owner: u64,
            endpoint: PlanQuotaEndpoint<'a>,
            authorize: &'a ReadPlanKey<'key>,
        ) -> PlanQuotaResult<'a> {
            Box::pin(async move {
                assert_eq!(owner, 7);
                let key = authorize()
                    .await
                    .ok_or(PlanQuotaFailure::CredentialUnavailable)?;
                assert_eq!(key, "synthetic-plan-key");
                let (call, result) = match endpoint {
                    PlanQuotaEndpoint::OpenCodeGo => (
                        "opencode",
                        json!({"usage":{"monthly":{"percent":14,"status":"ok"}}}),
                    ),
                    PlanQuotaEndpoint::CommandCodeIdentity => {
                        ("identity", json!({"org":{"id":"fixture org / id"}}))
                    }
                    PlanQuotaEndpoint::CommandCodeCredits { organization } => {
                        assert_eq!(organization, Some("fixture org / id"));
                        (
                            "credits",
                            json!({"credits":{"windowLimits":{"fiveHour":{"used":2,"cap":8}}}}),
                        )
                    }
                    PlanQuotaEndpoint::KimiUsage => (
                        "kimi",
                        json!({"usage":{"limit":"100","remaining":"65","resetTime":"2026-12-20T00:00:00Z"}}),
                    ),
                    PlanQuotaEndpoint::GlmCodingUsage => (
                        "glm",
                        json!({"data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":28,"nextResetTime":1765700000000i64}]}}),
                    ),
                    PlanQuotaEndpoint::CodexUsage { .. } => ("codex", json!({})),
                    PlanQuotaEndpoint::ClaudeUsage => ("claude", json!({})),
                };
                self.calls.lock().unwrap().push(call);
                Ok(result)
            })
        }
    }

    #[tokio::test]
    async fn first_party_reads_keep_the_vendor_meter_and_authorize_each_step() {
        let network = Fixture::default();
        let authorize =
            || -> PlanQuotaKey<'_> { Box::pin(async { Some("synthetic-plan-key".into()) }) };
        let go = read_account(&network, 7, "opencode_go", &authorize)
            .await
            .unwrap();
        assert_eq!(go["windows"][0]["name"], "monthly");
        assert_eq!(go["windows"][0]["used_percent"], 14.0);
        let code = read_account(&network, 7, "command_code", &authorize)
            .await
            .unwrap();
        assert_eq!(code["windows"][0]["name"], "rolling");
        assert_eq!(code["windows"][0]["used_percent"], 25.0);
        let kimi = read_account(&network, 7, "kimi_code", &authorize)
            .await
            .unwrap();
        assert_eq!(kimi["windows"][0]["used_percent"], 35.0);
        let glm = read_account(&network, 7, "glm_coding_plan", &authorize)
            .await
            .unwrap();
        assert_eq!(glm["windows"][0]["used_percent"], 28.0);

        let unavailable = || -> PlanQuotaKey<'_> { Box::pin(async { None }) };
        let failure = read_account(&network, 7, "opencode_go", &unavailable)
            .await
            .unwrap_err();
        assert_eq!(reason(failure), "credential_unavailable");
        assert_eq!(
            *network.calls.lock().unwrap(),
            ["opencode", "identity", "credits", "kimi", "glm"]
        );
    }
}
