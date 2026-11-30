//! Model-routing leaf owners, byte-identical to their Python oracles.
//!
//! `lib/model_routing/wire_grants.py` owns wire-level credential grants and
//! `lib/model_routing/offering_metadata.py` owns declared Model inheritance.
//! The Python modules keep their functions as the oracle and fall back to them
//! when this extension is absent.

pub mod candidate;
pub mod display_names;
pub mod offering;
pub mod subscriptions;
pub mod wire;

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::PyModule;

    use crate::{
        authorization_py, candidate_py, display_names_py, offering_py, subscriptions_py,
        traversal_py, wire_py,
    };

    #[pymodule]
    fn tofu_model_routing(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(wire_py::grant_for, module)?)?;
        module.add_function(wrap_pyfunction!(wire_py::grant_allows_wire, module)?)?;
        module.add_function(wrap_pyfunction!(
            wire_py::grant_exclusions_by_model,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            offering_py::declared_context_window,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            offering_py::inherited_model_fields,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            authorization_py::derive_cell_state,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            authorization_py::build_cell_states,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            display_names_py::canonical_display_name,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            display_names_py::resolve_display_name,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            display_names_py::is_derived_display_name,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            display_names_py::display_name_issues,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(candidate_py::account_quota_rank, module)?)?;
        module.add_function(wrap_pyfunction!(candidate_py::pricing_allowed, module)?)?;
        module.add_function(wrap_pyfunction!(candidate_py::eligible_accounts, module)?)?;
        module.add_function(wrap_pyfunction!(
            candidate_py::credential_authorization,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            traversal_py::iter_candidate_specs,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::canonical_subscription_id,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::is_folded_plan_template,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::companion_credit_provider_id,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::subscription_id_from_credit_provider,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::primary_provider_id_for_subscription,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::classify_provider,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::companion_api_preset,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::resolve_companion_base_url,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::account_default_scope,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(
            subscriptions_py::preferred_provider_rank,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(subscriptions_py::channel_tier, module)?)?;
        Ok(())
    }
}

#[cfg(feature = "python")]
mod authorization_py;

#[cfg(feature = "python")]
mod candidate_py;

#[cfg(feature = "python")]
mod display_names_py;

#[cfg(feature = "python")]
mod offering_py;

#[cfg(feature = "python")]
mod py_support;

#[cfg(feature = "python")]
mod subscriptions_py;

#[cfg(feature = "python")]
mod traversal_py;

#[cfg(feature = "python")]
mod wire_py;
