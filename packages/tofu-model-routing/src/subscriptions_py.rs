//! PyO3 bindings for `crate::subscriptions`.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::subscriptions;

fn plan_set(plan_ids: Option<Vec<String>>) -> BTreeSet<String> {
    plan_ids.unwrap_or_default().into_iter().collect()
}

#[pyfunction]
pub fn canonical_subscription_id(value: &str) -> String {
    subscriptions::canonical_subscription_id(value)
}

#[pyfunction]
pub fn is_folded_plan_template(template_key: &str) -> bool {
    subscriptions::is_folded_plan_template(template_key)
}

#[pyfunction]
pub fn companion_credit_provider_id(subscription_id: &str) -> String {
    subscriptions::companion_credit_provider_id(subscription_id)
}

#[pyfunction]
pub fn subscription_id_from_credit_provider(provider_id: &str) -> Option<String> {
    subscriptions::subscription_id_from_credit_provider(provider_id)
}

#[pyfunction]
pub fn primary_provider_id_for_subscription(subscription_id: &str) -> Option<String> {
    subscriptions::primary_provider_id_for_subscription(subscription_id)
}

#[pyfunction]
#[pyo3(signature = (provider_id, plan_subscription_ids=None))]
pub fn classify_provider(
    provider_id: &str,
    plan_subscription_ids: Option<Vec<String>>,
) -> (&'static str, Option<String>) {
    let (role, sub) =
        subscriptions::classify_provider(provider_id, &plan_set(plan_subscription_ids));
    (role.as_str(), sub)
}

#[pyfunction]
pub fn companion_api_preset<'py>(
    py: Python<'py>,
    subscription_id: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let preset = subscriptions::companion_api_preset(subscription_id);
    let dict = PyDict::new(py);
    dict.set_item("subscription_id", preset.subscription_id)?;
    dict.set_item("provider_id", preset.provider_id)?;
    dict.set_item("label", preset.label)?;
    dict.set_item("default_base_url", preset.default_base_url)?;
    dict.set_item("protocol", preset.protocol)?;
    dict.set_item("discovery_protocol", preset.discovery_protocol)?;
    dict.set_item("template_key", preset.template_key)?;
    dict.set_item("key_console_url", preset.key_console_url)?;
    dict.set_item("requires_custom_base_url", preset.requires_custom_base_url)?;
    Ok(dict)
}

#[pyfunction]
#[pyo3(signature = (subscription_id, custom_base_url=None))]
pub fn resolve_companion_base_url(
    subscription_id: &str,
    custom_base_url: Option<&str>,
) -> PyResult<String> {
    subscriptions::resolve_companion_base_url(subscription_id, custom_base_url)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
pub fn account_default_scope(method: &str) -> &'static str {
    subscriptions::account_default_scope(method)
}

#[pyfunction]
#[pyo3(signature = (provider_id, preferred_provider_id, plan_subscription_ids=None))]
pub fn preferred_provider_rank(
    provider_id: &str,
    preferred_provider_id: &str,
    plan_subscription_ids: Option<Vec<String>>,
) -> u8 {
    subscriptions::preferred_provider_rank(
        provider_id,
        preferred_provider_id,
        &plan_set(plan_subscription_ids),
    )
}

#[pyfunction]
#[pyo3(signature = (provider_id, plan_subscription_ids=None))]
pub fn channel_tier(provider_id: &str, plan_subscription_ids: Option<Vec<String>>) -> u8 {
    subscriptions::channel_tier(provider_id, &plan_set(plan_subscription_ids))
}
