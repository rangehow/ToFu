//! Native candidate traversal, mirroring `_iter_candidates` in
//! `lib/model_routing/candidate_compiler.py`.
//!
//! Selection resolution and `RouteCandidate` construction stay in Python; this
//! module owns the offering × deployment × credential × account eligibility
//! loops, health/quota admission, and the score/reason tuple.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList, PyTuple};

use crate::candidate;
use crate::candidate_py::{contains_text, credential_authorization_core, float_or_zero};
use crate::py_support::{get_or_none, text_or_empty};
use crate::subscriptions;

fn mapping<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
    value.cast::<PyDict>().cloned().map_err(|_| {
        pyo3::exceptions::PyTypeError::new_err("expected a mapping in routing indexes")
    })
}

fn required<'py>(value: &Bound<'py, PyAny>, key: &str) -> PyResult<Bound<'py, PyAny>> {
    get_or_none(value, key)?.ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(key.to_owned()))
}

fn index<'py>(idx: &Bound<'py, PyAny>, key: &str) -> PyResult<Bound<'py, PyDict>> {
    mapping(&required(idx, key)?)
}

fn text(value: &Bound<'_, PyAny>, key: &str) -> PyResult<String> {
    text_or_empty(get_or_none(value, key)?.as_ref())
}

fn truthy(value: Option<&Bound<'_, PyAny>>) -> PyResult<bool> {
    match value {
        Some(value) => value.is_truthy(),
        None => Ok(false),
    }
}

fn int_or(py: Python<'_>, value: Option<&Bound<'_, PyAny>>, default: i64) -> PyResult<i64> {
    let Some(value) = value else {
        return Ok(default);
    };
    if value.is_none() {
        return Ok(default);
    }
    if let Ok(number) = value.extract::<i64>() {
        return Ok(number);
    }
    py.import("builtins")?
        .getattr("int")?
        .call1((value,))?
        .extract()
}

fn model_ref(row: &Bound<'_, PyAny>) -> PyResult<(String, String)> {
    Ok((text(row, "creator_id")?, text(row, "model_id")?))
}

fn find_model<'py>(
    idx: &Bound<'py, PyAny>,
    creator_id: &str,
    model_id: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let models = index(idx, "models")?;
    for (key, row) in models.iter() {
        let key_creator: String = key.getattr("creator_id")?.extract()?;
        let key_model: String = key.getattr("model_id")?.extract()?;
        if key_creator == creator_id && key_model == model_id {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

fn registration_ready(model: &Bound<'_, PyAny>) -> PyResult<bool> {
    match get_or_none(model, "registration_state")? {
        None => Ok(true),
        Some(value) => Ok(text_or_empty(Some(&value))? == "ready"),
    }
}

fn reject(rejections: Option<&Bound<'_, PyAny>>, reason: &str) -> PyResult<()> {
    if let Some(rejections) = rejections {
        if let Ok(dict) = rejections.cast::<PyDict>() {
            let current = dict
                .get_item(reason)?
                .and_then(|value| value.extract::<i64>().ok())
                .unwrap_or(0);
            dict.set_item(reason, current + 1)?;
        }
    }
    Ok(())
}

fn health_state(
    callback: Option<&Bound<'_, PyAny>>,
    provider: &Bound<'_, PyAny>,
    deployment: &Bound<'_, PyAny>,
    connection: &Bound<'_, PyAny>,
    credential: &Bound<'_, PyAny>,
    account_id: &str,
) -> PyResult<(bool, f64, Vec<String>)> {
    let Some(callback) = callback else {
        return Ok((false, 0.0, Vec::new()));
    };
    let result = callback.call1((provider, deployment, connection, credential, account_id))?;
    let tuple = result.cast::<PyTuple>()?;
    let unavailable = tuple.get_item(0)?.extract::<bool>()?;
    let penalty = tuple.get_item(1)?.extract::<f64>()?;
    let mut reasons = Vec::new();
    if let Ok(list) = tuple.get_item(2)?.cast::<PyList>() {
        for reason in list.iter() {
            reasons.push(reason.extract::<String>()?);
        }
    }
    Ok((unavailable, penalty, reasons))
}

fn quota_rank(quota: &Bound<'_, PyAny>, account_id: &str) -> PyResult<(bool, i64)> {
    if let Ok(dict) = quota.cast::<PyDict>() {
        if let Some(value) = dict.get_item(account_id)? {
            let tuple = value.cast::<PyTuple>()?;
            return Ok((
                tuple.get_item(0)?.extract::<bool>()?,
                tuple.get_item(1)?.extract::<i64>()?,
            ));
        }
    }
    Ok((false, 0))
}

fn eligible_accounts_for(
    idx: &Bound<'_, PyAny>,
    fingerprints: &[String],
    now: f64,
) -> PyResult<Vec<(String, bool)>> {
    if fingerprints.is_empty() {
        return Ok(vec![(String::new(), false)]);
    }
    let document = index(idx, "document")?;
    let Some(rows) = get_or_none(&document, "subscription_accounts")? else {
        return Ok(vec![(String::new(), false)]);
    };
    let mut extracted = Vec::new();
    for row in rows.try_iter()? {
        let row = row?;
        let is_default = match get_or_none(&row, "is_default")? {
            Some(value) => value.is_truthy()?,
            None => false,
        };
        extracted.push(candidate::AccountRow {
            account_id: text(&row, "account_id")?,
            is_default,
            provider: text(&row, "provider")?,
            subject_fingerprint: text(&row, "subject_fingerprint")?,
            expires_at: float_or_zero(row.py(), get_or_none(&row, "expires_at")?.as_ref())?,
        });
    }
    let fingerprints = fingerprints.iter().cloned().collect();
    Ok(candidate::eligible_accounts(&extracted, &fingerprints, now))
}

fn dispatch_ok(
    callback: &Bound<'_, PyAny>,
    offering: &Bound<'_, PyAny>,
    required_capabilities: &[String],
) -> PyResult<bool> {
    let required = PyTuple::new(offering.py(), required_capabilities)?;
    callback.call1((offering, required))?.extract()
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
pub fn iter_candidate_specs<'py>(
    py: Python<'py>,
    idx: &Bound<'py, PyAny>,
    target_offerings: &Bound<'py, PyAny>,
    target_model: Option<(String, String)>,
    provider_scope: Option<String>,
    preferred_provider_id: &str,
    required_capabilities: Vec<String>,
    required_context: i64,
    required_protocols: Vec<String>,
    cache_affinity_connection_id: &str,
    excluded_deployment_ids: Vec<String>,
    excluded_connection_ids: Vec<String>,
    excluded_credential_ids: Vec<String>,
    one_authorization_witness: bool,
    health_state_callback: Option<&Bound<'py, PyAny>>,
    quota_ranks: &Bound<'py, PyAny>,
    rejections: Option<&Bound<'py, PyAny>>,
    max_input_price: Option<f64>,
    max_output_price: Option<f64>,
    price_currency: &str,
    dispatch_ok_callback: &Bound<'py, PyAny>,
    now: f64,
) -> PyResult<Bound<'py, PyList>> {
    let out = PyList::empty(py);
    let accesses = index(idx, "accesses")?;
    let providers = index(idx, "providers")?;
    let connections = index(idx, "connections")?;
    let deployments_by_offering = index(idx, "deployments_by_offering")?;
    let credentials_by_access = index(idx, "credentials_by_access")?;
    let accounts_by_credential = match get_or_none(idx, "accounts_by_credential")? {
        Some(value) => value.cast::<PyDict>().ok().cloned(),
        None => None,
    };
    let mut plan_subscription_ids = BTreeSet::new();
    if let Some(plan_ids) = get_or_none(idx, "plan_subscription_ids")? {
        if !plan_ids.is_none() {
            for item in plan_ids.try_iter()? {
                let id = text_or_empty(Some(&item?))?;
                if !id.is_empty() {
                    plan_subscription_ids.insert(id);
                }
            }
        }
    }
    let revoked_grants =
        get_or_none(idx, "revoked_grants")?.unwrap_or_else(|| PyDict::new(py).into_any());

    let offerings = target_offerings.try_iter()?.collect::<PyResult<Vec<_>>>()?;
    if offerings.is_empty() {
        reject(rejections, "offering_missing")?;
    }
    for offering in offerings {
        let offering = offering;
        let offering_model = get_or_none(&offering, "model")?;
        let bound_model = match offering_model.as_ref() {
            Some(model) if !model.is_none() => {
                let (creator_id, model_id) = model_ref(model)?;
                find_model(idx, &creator_id, &model_id)?
            }
            _ => None,
        };
        let Some(bound_model) = bound_model else {
            reject(rejections, "model_identity_pending")?;
            continue;
        };
        if !registration_ready(&bound_model)? {
            reject(rejections, "model_registration_incomplete")?;
            continue;
        }
        if !truthy(get_or_none(&offering, "enabled")?.as_ref())? {
            reject(rejections, "offering_disabled")?;
            continue;
        }
        if truthy(get_or_none(&offering, "stale")?.as_ref())? {
            reject(rejections, "offering_stale")?;
            continue;
        }
        let offering_capabilities = required(&offering, "capabilities")?;
        let mut missing = false;
        for capability in &required_capabilities {
            if !contains_text(&offering_capabilities, capability)? {
                missing = true;
                break;
            }
        }
        if missing {
            reject(rejections, "capabilities_missing")?;
            continue;
        }
        let offering_context: i64 = required(&offering, "context_window")?.extract()?;
        if required_context > offering_context {
            reject(rejections, "context_insufficient")?;
            continue;
        }
        let pricing = get_or_none(&offering, "actual_pricing")?;
        let pricing_allowed = if max_input_price.is_none() && max_output_price.is_none() {
            true
        } else {
            match pricing.as_ref() {
                Some(pricing) if !pricing.is_none() => {
                    let currency = text_or_empty(get_or_none(pricing, "currency")?.as_ref())?;
                    let currency = if currency.is_empty() {
                        "USD".to_owned()
                    } else {
                        currency
                    };
                    let input = float_or_zero(py, get_or_none(pricing, "input")?.as_ref())?;
                    let output = float_or_zero(py, get_or_none(pricing, "output")?.as_ref())?;
                    candidate::pricing_allowed(
                        input,
                        output,
                        &currency,
                        max_input_price,
                        max_output_price,
                        price_currency,
                    )
                }
                _ => false,
            }
        };
        if !pricing_allowed {
            reject(rejections, "pricing_policy_denied")?;
            continue;
        }
        let access_id = text(&offering, "provider_access_id")?;
        let access = required(&accesses, &access_id)?;
        let provider_id = text(&access, "provider_id")?;
        let provider = required(&providers, &provider_id)?;
        if provider_id == "oauth_codex" && text(&offering, "identity_state")? != "confirmed" {
            reject(rejections, "model_identity_pending")?;
            continue;
        }
        if !truthy(get_or_none(&access, "enabled")?.as_ref())? {
            reject(rejections, "provider_access_disabled")?;
            continue;
        }
        if provider_scope
            .as_deref()
            .is_some_and(|scope| scope != provider_id)
        {
            continue;
        }
        let credentials_value = required(&credentials_by_access, &access_id)?;
        let credentials = credentials_value
            .try_iter()?
            .collect::<PyResult<Vec<_>>>()?;
        if credentials.is_empty() {
            reject(rejections, "credential_missing")?;
        }
        let offering_id = text(&offering, "offering_id")?;
        let offering_identity = text(&offering, "identity_state")?;
        let deployment_value = required(&deployments_by_offering, &offering_id)?;
        for deployment in deployment_value.try_iter()? {
            let deployment = deployment?;
            let mut witness_yielded = false;
            let deployment_id = text(&deployment, "deployment_id")?;
            if excluded_deployment_ids
                .iter()
                .any(|id| id == &deployment_id)
            {
                reject(rejections, "deployment_excluded")?;
                continue;
            }
            if offering_identity == "pending_identity" && provider_scope.is_none() {
                continue;
            }
            let connection_id = text(&deployment, "connection_id")?;
            let connection = required(&connections, &connection_id)?;
            if truthy(get_or_none(&deployment, "registration_issues")?.as_ref())? {
                reject(rejections, "model_registration_incomplete")?;
                continue;
            }
            if !truthy(get_or_none(&connection, "enabled")?.as_ref())? {
                reject(rejections, "connection_disabled")?;
                continue;
            }
            if excluded_connection_ids
                .iter()
                .any(|id| id == &connection_id)
            {
                reject(rejections, "connection_excluded")?;
                continue;
            }
            let protocol = text(&connection, "protocol")?;
            if !required_protocols.is_empty()
                && !required_protocols.iter().any(|item| item == &protocol)
            {
                reject(rejections, "protocol_mismatch")?;
                continue;
            }
            for credential in &credentials {
                if !truthy(get_or_none(credential, "enabled")?.as_ref())? {
                    reject(rejections, "credential_disabled")?;
                    continue;
                }
                let credential_id = text(credential, "credential_id")?;
                if excluded_credential_ids
                    .iter()
                    .any(|id| id == &credential_id)
                {
                    reject(rejections, "credential_excluded")?;
                    continue;
                }
                let wire_model_id = text(&deployment, "wire_model_id")?;
                let model_ref_value = if offering_identity == "confirmed" {
                    target_model
                        .as_ref()
                        .map(|(creator, model)| (creator.as_str(), model.as_str()))
                } else {
                    None
                };
                let (credential_rejection, account_fingerprints) = credential_authorization_core(
                    credential,
                    &connection_id,
                    model_ref_value,
                    &wire_model_id,
                    &revoked_grants,
                )?;
                if let Some(reason) = credential_rejection {
                    reject(rejections, &reason)?;
                    continue;
                }
                if !account_fingerprints.is_empty()
                    && (protocol != "openai_responses"
                        || truthy(get_or_none(&connection, "adapter")?.as_ref())?)
                {
                    reject(rejections, "protocol_mismatch")?;
                    continue;
                }
                if !account_fingerprints.is_empty()
                    && !required_capabilities.is_empty()
                    && !dispatch_ok(dispatch_ok_callback, &offering, &required_capabilities)?
                {
                    reject(rejections, "capabilities_missing")?;
                    continue;
                }
                let plan_account = accounts_by_credential.as_ref().and_then(|accounts| {
                    accounts
                        .get_item((provider_id.as_str(), credential_id.as_str()))
                        .ok()
                        .flatten()
                });
                let accounts = if !account_fingerprints.is_empty() {
                    eligible_accounts_for(idx, &account_fingerprints, now)?
                } else {
                    match plan_account {
                        Some(account) => vec![(
                            text(&account, "account_id")?,
                            truthy(get_or_none(&account, "is_default")?.as_ref())?,
                        )],
                        None => vec![(String::new(), false)],
                    }
                };
                let accounts = if accounts.is_empty() {
                    vec![(String::new(), false)]
                } else {
                    accounts
                };
                for (account_id, account_default) in accounts {
                    let (unavailable, health_penalty, health_reasons) = health_state(
                        health_state_callback,
                        &provider,
                        &deployment,
                        &connection,
                        credential,
                        &account_id,
                    )?;
                    if unavailable {
                        reject(rejections, "health_unavailable")?;
                        continue;
                    }
                    let (quota_exhausted, quota_rank) = quota_rank(quota_ranks, &account_id)?;
                    if quota_exhausted {
                        reject(rejections, "account_quota_exhausted")?;
                        continue;
                    }
                    let input = float_or_zero(
                        py,
                        pricing
                            .as_ref()
                            .and_then(|pricing| get_or_none(pricing, "input").ok().flatten())
                            .as_ref(),
                    )?;
                    let output = float_or_zero(
                        py,
                        pricing
                            .as_ref()
                            .and_then(|pricing| get_or_none(pricing, "output").ok().flatten())
                            .as_ref(),
                    )?;
                    let price_score = input + output;
                    let preferred_rank = subscriptions::preferred_provider_rank(
                        &provider_id,
                        preferred_provider_id,
                        &plan_subscription_ids,
                    );
                    let channel_tier =
                        subscriptions::channel_tier(&provider_id, &plan_subscription_ids);
                    let cache_rank = if cache_affinity_connection_id == connection_id {
                        0
                    } else {
                        1
                    };
                    let latency_value = match get_or_none(&connection, "latency_ms")? {
                        Some(value) if value.is_truthy()? => Some(value),
                        _ => match get_or_none(&offering, "latency_ms")? {
                            Some(value) if value.is_truthy()? => Some(value),
                            _ => None,
                        },
                    };
                    let latency = float_or_zero(py, latency_value.as_ref())?;
                    let score = PyList::empty(py);
                    score.append(preferred_rank)?;
                    score.append(int_or(
                        py,
                        get_or_none(&offering, "priority")?.as_ref(),
                        100,
                    )?)?;
                    score.append(health_penalty)?;
                    score.append(channel_tier)?;
                    score.append(cache_rank)?;
                    score.append(int_or(
                        py,
                        get_or_none(&connection, "priority")?.as_ref(),
                        100,
                    )?)?;
                    score.append(int_or(
                        py,
                        get_or_none(&deployment, "priority")?.as_ref(),
                        100,
                    )?)?;
                    score.append(latency)?;
                    score.append(price_score)?;
                    score.append(provider_id.as_str())?;
                    score.append(deployment_id.as_str())?;
                    score.append(credential_id.as_str())?;
                    score.append(quota_rank)?;
                    score.append(if account_default { 0 } else { 1 })?;
                    score.append(account_id.as_str())?;
                    let score = PyTuple::new(py, score.iter())?;
                    let mut reasons = Vec::new();
                    reasons.push(
                        if preferred_rank == 0 && !preferred_provider_id.is_empty() {
                            "preferred_provider".to_owned()
                        } else if preferred_rank == 1 {
                            "subscription_credit_overflow".to_owned()
                        } else {
                            "eligible_provider".to_owned()
                        },
                    );
                    reasons.push(
                        if cache_rank == 0 && !cache_affinity_connection_id.is_empty() {
                            "cache_affinity".to_owned()
                        } else {
                            "score_ranked".to_owned()
                        },
                    );
                    reasons.extend(health_reasons);
                    if channel_tier == 1 {
                        reasons.push("subscription_api_credit".to_owned());
                    }
                    if !account_id.is_empty() {
                        reasons.push(if account_default {
                            "default_account".to_owned()
                        } else {
                            "eligible_account".to_owned()
                        });
                        if quota_rank != 0 {
                            reasons.push("quota_nearly_spent".to_owned());
                        }
                    }
                    let reasons = PyTuple::new(py, reasons)?;
                    let fingerprints = PyTuple::new(py, account_fingerprints.iter())?;
                    let spec = PyDict::new(py);
                    match target_model.as_ref() {
                        Some((creator, model)) => {
                            spec.set_item("model", find_model(idx, creator, model)?)?;
                        }
                        None => spec.set_item("model", py.None())?,
                    }
                    spec.set_item("provider", &provider)?;
                    spec.set_item("provider_access", &access)?;
                    spec.set_item("offering", &offering)?;
                    spec.set_item("deployment", &deployment)?;
                    spec.set_item("connection", &connection)?;
                    spec.set_item("credential", credential)?;
                    spec.set_item("score", score)?;
                    spec.set_item("selection_reasons", reasons)?;
                    spec.set_item("codex_account_fingerprints", fingerprints)?;
                    spec.set_item(
                        "subscription_account_id",
                        if account_fingerprints.is_empty() {
                            ""
                        } else {
                            account_id.as_str()
                        },
                    )?;
                    out.append(spec)?;
                    if one_authorization_witness {
                        witness_yielded = true;
                        break;
                    }
                }
                if witness_yielded {
                    break;
                }
            }
        }
    }
    Ok(out)
}
