//! SQL authority for Research draft receipts and their exact wallet hold.

use crate::{
    error::{fail, OpResult},
    ops::identity,
    payload::Payload,
    session::Session,
};
use serde_json::Value;
use tofu_contracts::direct_model_pricing::{hold_micro, usd_rates};

fn forbidden<T>() -> OpResult<T> {
    fail("database_forbidden", "Research protocol draft escaped the verified source, price or owner")
}

pub(crate) fn authorize_record(session: &Session<'_>, operation: &str, payload: &Payload, owner: i64) -> OpResult<()> {
    use sha2::{Digest, Sha256};
    use tofu_contracts::research_protocol_draft::{self as drafts, DraftScope};
    let Some(key) = payload.get("key").and_then(Value::as_str).filter(|key| drafts::owned_key(owner as u64, key))
    else {
        return forbidden();
    };
    if operation == "record.get" {
        return Ok(());
    }
    let draft = &payload["value"];
    let scope: DraftScope = match serde_json::from_value(draft["scope"].clone()) {
        Ok(scope) => scope,
        Err(_) => return forbidden(),
    };
    let request = format!("{:x}", Sha256::digest(scope.identity_material().expect("typed Research draft scope")));
    let identity = drafts::request_id(&request).expect("Research draft digest");
    if draft["owner"].as_i64() != Some(owner)
        || scope.owner != owner as u64
        || !scope.tenant.is_empty()
        || format!("{owner}:{identity}") != key
        || scope.retry_digest.as_deref().is_some_and(|digest| !drafts::digest_hex(digest))
        || !drafts::digest_hex(&scope.prompt_digest)
    {
        return forbidden();
    }
    let Some(wallet) = draft["wallet"].as_str().filter(|wallet| scope.wallet.as_deref() == Some(wallet)) else {
        return forbidden();
    };
    identity::require_wallet_owner(session, wallet, owner)?;
    let Some(expected_version) = payload.get("expected_version").and_then(Value::as_u64) else {
        return forbidden();
    };
    if expected_version > 0 {
        let prior = crate::ops::core::records::record_get_value(session, drafts::NAMESPACE, key)?;
        let mut pinned = draft.clone();
        pinned["response"] = Value::Null;
        if prior["version"].as_u64() != Some(expected_version)
            || prior["value"] != pinned
            || !draft["response"].is_object()
        {
            return forbidden();
        }
        let response = &draft["response"];
        let quote = &response["quote"];
        if quote.is_null() {
            if !response["text"].is_null() {
                return forbidden();
            }
        } else {
            let routing = &draft["routing"];
            let price = &routing["pricing"];
            let snapshot = &quote["snapshot"];
            let exact_rates = ["input", "output", "cache_read", "cache_write"]
                .into_iter()
                .all(|key| snapshot["rates"][key].as_f64() == price[key].as_f64());
            let cost = quote["cost_micro"].as_i64();
            if quote["model"] != routing["model"]
                || quote["provider_id"] != routing["provider"]
                || snapshot["source"] != "model_routing_actual_pricing"
                || !exact_rates
                || cost != snapshot["totalMicro"].as_i64()
                || !cost.zip(draft["held_micro"].as_i64()).is_some_and(|(cost, held)| cost >= 0 && cost <= held)
            {
                return forbidden();
            }
        }
        return Ok(());
    }
    if !draft["response"].is_null() {
        return forbidden();
    }
    let source_key = format!("{owner}:{}", scope.source_task_id);
    let run =
        crate::ops::core::records::record_get_value(session, tofu_contracts::research_discovery::RUNS, &source_key)?;
    let accepted = run["value"]["result"]["accepted"]
        .as_array()
        .is_some_and(|ideas| ideas.iter().filter(|idea| idea["id"].as_str() == Some(&scope.idea_id)).count() == 1);
    if run["version"].as_u64() != Some(scope.source_version)
        || run["value"]["task_id"].as_str() != Some(&scope.source_task_id)
        || run["value"]["schema_version"] != 1
        || !matches!(run["value"]["status"].as_str(), Some("done" | "degraded"))
        || !accepted
    {
        return forbidden();
    }
    let route = &draft["routing"];
    let args =
        Payload::from_iter([("owner_user_id".into(), Value::from(owner)), ("tenant_id".into(), Value::from(""))]);
    let authority = (crate::ops::registry()["model_routing.get"].handler)(session, &args)?;
    let document = &authority["document"];
    let offer = document["offerings"].as_array().and_then(|rows| {
        rows.iter()
            .find(|row| row["offering_id"] == route["offering"] && row["enabled"] == true && row["stale"] != true)
    });
    let Some(offer) = offer else { return forbidden() };
    let deployment = document["deployments"].as_array().and_then(|rows| {
        rows.iter().find(|row| row["deployment_id"] == route["deployment"] && row["offering_id"] == route["offering"])
    });
    let Some(deployment) = deployment else { return forbidden() };
    let access = document["provider_accesses"].as_array().and_then(|rows| {
        rows.iter().find(|row| row["provider_access_id"] == offer["provider_access_id"] && row["enabled"] == true)
    });
    let Some(access) = access else { return forbidden() };
    let output = deployment["max_output_tokens"]
        .as_u64()
        .filter(|tokens| *tokens > 0)
        .unwrap_or(drafts::MAX_OUTPUT_TOKENS)
        .min(drafts::MAX_OUTPUT_TOKENS);
    let verified_hold = usd_rates(&offer["actual_pricing"])
        .and_then(|rates| hold_micro(rates, offer["context_window"].as_u64()?, output, draft["margin"].as_f64()?));
    let requested_model_matches = match scope.model.split_once('/') {
        Some((creator, model)) => {
            offer["model"]["creator_id"].as_str() == Some(creator) && offer["model"]["model_id"].as_str() == Some(model)
        }
        None => offer["model"]["model_id"].as_str() == Some(&scope.model),
    };
    if !requested_model_matches
        || authority["revision"] != route["revision"]
        || route["pricing"] != offer["actual_pricing"]
        || route["context_window"] != offer["context_window"]
        || route["output_tokens"].as_u64() != Some(output)
        || route["provider"] != access["provider_id"]
        || route["model"] != offer["model"]["model_id"]
        || draft["held_micro"].as_i64().filter(|held| *held > 0) != verified_hold
    {
        return forbidden();
    }
    Ok(())
}

pub(crate) fn authorize_wallet(
    session: &Session<'_>,
    operation: &str,
    payload: &Payload,
    owner: i64,
    wallet: &str,
    request: &str,
) -> OpResult<()> {
    use tofu_contracts::research_protocol_draft::NAMESPACE;
    let draft = crate::ops::core::records::record_get_value(session, NAMESPACE, &format!("{owner}:{request}"))?;
    let draft = &draft["value"];
    if draft["owner"].as_i64() != Some(owner) || draft["wallet"].as_str() != Some(wallet) {
        return forbidden();
    }
    let response = &draft["response"];
    match (operation, payload.get("kind").and_then(Value::as_str)) {
        ("billing.wallet.apply", Some("reserve")) => {
            if !response.is_null()
                || draft["held_micro"].as_i64().and_then(i64::checked_neg)
                    != payload.get("amount_micro").and_then(Value::as_i64)
            {
                return forbidden();
            }
        }
        ("billing.wallet.apply", Some("request_admission")) => {
            let note = payload
                .get("note")
                .and_then(Value::as_str)
                .and_then(|note| serde_json::from_str::<Value>(note).ok())
                .unwrap_or(Value::Null);
            if !response.is_null()
                || note["model"] != draft["routing"]["model"]
                || note["provider"] != draft["routing"]["provider"]
            {
                return forbidden();
            }
        }
        ("billing.wallet.apply", Some("request_invoice")) => {
            let invoice = payload
                .get("note")
                .and_then(Value::as_str)
                .and_then(|note| serde_json::from_str::<Value>(note).ok())
                .unwrap_or(Value::Null);
            let expected_quotes: Vec<&Value> =
                response.get("quote").filter(|quote| quote.is_object()).into_iter().collect();
            let cost = expected_quotes.first().and_then(|quote| quote["cost_micro"].as_i64()).unwrap_or(0);
            if !response.is_object()
                || invoice["owner_user_id"].as_i64() != Some(owner)
                || invoice["wallet_user_id"].as_str() != Some(wallet)
                || invoice["request_id"].as_str() != Some(request)
                || invoice["reserved_micro"] != draft["held_micro"]
                || invoice["prepared_attempt_count"] != 1
                || invoice["cost_micro"].as_i64() != Some(cost)
                || invoice["quotes"] != serde_json::json!(expected_quotes)
            {
                return forbidden();
            }
        }
        ("billing.wallet.settle", _)
            if (!response.is_object() || payload.get("reserved_micro") != draft.get("held_micro")) =>
        {
            return forbidden();
        }
        _ => {}
    }
    Ok(())
}
