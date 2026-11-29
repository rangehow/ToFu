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

fn float_or_zero(py: Python<'_>, value: Option<&Bound<'_, PyAny>>) -> PyResult<f64> {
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
