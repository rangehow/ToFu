//! Python bindings for the candidate-compiler eligibility helpers.

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList, PyTuple};

use crate::candidate::{self, QuotaSnapshot, QuotaWindow};
use crate::py_support::{get_or_none, text_or_empty};

fn as_float(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<f64> {
    if let Ok(number) = value.extract::<f64>() {
        return Ok(number);
    }
    py.import("builtins")?
        .getattr("float")?
        .call1((value,))?
        .extract()
}

pub(crate) fn float_or_zero(py: Python<'_>, value: Option<&Bound<'_, PyAny>>) -> PyResult<f64> {
    let Some(value) = value else {
        return Ok(0.0);
    };
    if !value.is_truthy()? {
        return Ok(0.0);
    }
    as_float(py, value)
}

fn quota_window(value: &Bound<'_, PyAny>) -> PyResult<QuotaWindow> {
    let resets_at = match get_or_none(value, "resets_at")? {
        None => None,
        Some(value) if value.is_none() => None,
        Some(value) => Some(as_float(value.py(), &value)?),
    };
    let window_minutes = match get_or_none(value, "window_minutes")? {
        Some(value) if value.is_truthy()? => Some(as_float(value.py(), &value)?),
        _ => None,
    };
    let used_percent = float_or_zero(value.py(), get_or_none(value, "used_percent")?.as_ref())?;
    Ok(QuotaWindow {
        resets_at,
        window_minutes,
        used_percent,
    })
}

#[pyfunction]
pub fn account_quota_rank(
    py: Python<'_>,
    snapshot: Option<&Bound<'_, PyAny>>,
    now: f64,
) -> PyResult<(bool, u8)> {
    let Some(snapshot) = snapshot else {
        return Ok((false, 0));
    };
    if !snapshot.is_truthy()? {
        return Ok((false, 0));
    }
    let captured_at = float_or_zero(py, get_or_none(snapshot, "captured_at")?.as_ref())?;
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        if let Some(window) = get_or_none(snapshot, key)? {
            if window.cast::<PyDict>().is_ok() {
                windows.push(quota_window(&window)?);
            }
        }
    }
    if let Some(listed) = get_or_none(snapshot, "windows")? {
        if listed.is_instance_of::<PyList>() || listed.is_instance_of::<PyTuple>() {
            for window in listed.try_iter()? {
                let window = window?;
                if window.cast::<PyDict>().is_ok() {
                    windows.push(quota_window(&window)?);
                }
            }
        }
    }
    let snapshot = QuotaSnapshot {
        captured_at,
        windows,
    };
    Ok(candidate::account_quota_rank(Some(&snapshot), now))
}

pub(crate) fn contains_text(values: &Bound<'_, PyAny>, needle: &str) -> PyResult<bool> {
    for value in values.try_iter()? {
        if value?
            .extract::<String>()
            .is_ok_and(|value| value == needle)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn grant_matches(grant: &Bound<'_, PyAny>, creator_id: &str, model_id: &str) -> PyResult<bool> {
    Ok(
        text_or_empty(get_or_none(grant, "creator_id")?.as_ref())? == creator_id
            && text_or_empty(get_or_none(grant, "model_id")?.as_ref())? == model_id,
    )
}

fn grant_excludes_wire(grant: &Bound<'_, PyAny>, wire_model_id: &str) -> PyResult<bool> {
    match get_or_none(grant, "excluded_wire_model_ids")? {
        Some(values) if !values.is_none() => contains_text(&values, wire_model_id),
        _ => Ok(false),
    }
}

pub(crate) fn credential_authorization_core<'py>(
    credential: &Bound<'py, PyAny>,
    connection_id: &str,
    model_ref: Option<(&str, &str)>,
    wire_model_id: &str,
    revoked_grants: &Bound<'py, PyAny>,
) -> PyResult<(Option<String>, Vec<String>)> {
    let authorization = get_or_none(credential, "authorization")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("authorization"))?;
    let connection_ids = get_or_none(&authorization, "connection_ids")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("connection_ids"))?;
    if !contains_text(&connection_ids, connection_id)? {
        return Ok((Some("credential_connection_denied".to_owned()), Vec::new()));
    }
    let account_grants = get_or_none(&authorization, "codex_account_grants")?;
    let account_grants_truthy = match &account_grants {
        Some(value) => value.is_truthy()?,
        None => false,
    };
    let Some((creator_id, model_id)) = model_ref else {
        let rejection = account_grants_truthy.then(|| "credential_model_denied".to_owned());
        return Ok((rejection, Vec::new()));
    };
    let models = get_or_none(&authorization, "models")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("models"))?;
    for grant in models.try_iter()? {
        let grant = grant?;
        if grant_matches(&grant, creator_id, model_id)? {
            if grant_excludes_wire(&grant, wire_model_id)? {
                return Ok((Some("credential_wire_denied".to_owned()), Vec::new()));
            }
            return Ok((None, Vec::new()));
        }
    }
    let kind = text_or_empty(get_or_none(credential, "kind")?.as_ref())?;
    if !account_grants_truthy || kind != "oauth" {
        return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
    }
    let credential_id = get_or_none(credential, "credential_id")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("credential_id"))?;
    if let Ok(revoked_map) = revoked_grants.cast::<PyDict>() {
        if let Some(revoked) = revoked_map.get_item((credential_id, creator_id, model_id))? {
            if let Some(model_revoked) = get_or_none(&revoked, "model_revoked")? {
                if model_revoked.is_truthy()? {
                    return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
                }
            }
            if let Some(values) = get_or_none(&revoked, "excluded_wire_model_ids")? {
                if contains_text(&values, wire_model_id)? {
                    return Ok((Some("credential_wire_denied".to_owned()), Vec::new()));
                }
            }
        }
    }
    let mut accounts = Vec::new();
    if let Some(account_grants) = account_grants {
        if let Ok(account_map) = account_grants.cast::<PyDict>() {
            for (account, grants) in account_map.iter() {
                let mut matched = false;
                for grant in grants.try_iter()? {
                    let grant = grant?;
                    if grant_matches(&grant, creator_id, model_id)?
                        && text_or_empty(get_or_none(&grant, "wire_model_id")?.as_ref())?
                            == wire_model_id
                    {
                        matched = true;
                        break;
                    }
                }
                if matched {
                    accounts.push(account.extract::<String>()?);
                }
            }
        }
    }
    if accounts.is_empty() {
        return Ok((Some("credential_model_denied".to_owned()), Vec::new()));
    }
    accounts.sort();
    Ok((None, accounts))
}

#[pyfunction]
pub fn credential_authorization<'py>(
    py: Python<'py>,
    credential: &Bound<'py, PyAny>,
    connection_id: &str,
    model_ref: Option<(String, String)>,
    wire_model_id: &str,
    revoked_grants: &Bound<'py, PyAny>,
) -> PyResult<(Option<String>, Bound<'py, PyTuple>)> {
    let (rejection, accounts) = credential_authorization_core(
        credential,
        connection_id,
        model_ref
            .as_ref()
            .map(|(creator, model)| (creator.as_str(), model.as_str())),
        wire_model_id,
        revoked_grants,
    )?;
    Ok((rejection, PyTuple::new(py, accounts)?))
}

#[pyfunction]
pub fn eligible_accounts(
    rows: &Bound<'_, PyAny>,
    fingerprints: Vec<String>,
    now: f64,
) -> PyResult<Vec<(String, bool)>> {
    let mut extracted = Vec::new();
    for row in rows.try_iter()? {
        let row = row?;
        let is_default = match get_or_none(&row, "is_default")? {
            Some(value) => value.is_truthy()?,
            None => false,
        };
        extracted.push(crate::candidate::AccountRow {
            account_id: text_or_empty(get_or_none(&row, "account_id")?.as_ref())?,
            is_default,
            provider: text_or_empty(get_or_none(&row, "provider")?.as_ref())?,
            subject_fingerprint: text_or_empty(get_or_none(&row, "subject_fingerprint")?.as_ref())?,
            expires_at: float_or_zero(row.py(), get_or_none(&row, "expires_at")?.as_ref())?,
        });
    }
    let fingerprints = fingerprints.into_iter().collect();
    Ok(candidate::eligible_accounts(&extracted, &fingerprints, now))
}

#[pyfunction]
pub fn pricing_allowed(
    py: Python<'_>,
    offering: &Bound<'_, PyAny>,
    max_input: Option<f64>,
    max_output: Option<f64>,
    price_currency: &str,
) -> PyResult<bool> {
    if max_input.is_none() && max_output.is_none() {
        return Ok(true);
    }
    let Some(pricing) = get_or_none(offering, "actual_pricing")? else {
        return Ok(false);
    };
    if pricing.cast::<PyDict>().is_err() {
        return Ok(false);
    }
    let currency = text_or_empty(get_or_none(&pricing, "currency")?.as_ref())?;
    let currency = if currency.is_empty() {
        "USD".to_owned()
    } else {
        currency
    };
    let input = float_or_zero(py, get_or_none(&pricing, "input")?.as_ref())?;
    let output = float_or_zero(py, get_or_none(&pricing, "output")?.as_ref())?;
    Ok(candidate::pricing_allowed(
        input,
        output,
        &currency,
        max_input,
        max_output,
        price_currency,
    ))
}
