//! Pure-Rust LLM dispatch domain, slot scoring, contention, retry, cache-settle,
//! quota-watch, discovery, catalog sync, and persistent JSON-lines RPC engine.
//!
//! Standalone `rlib` embeddable directly by `tofu-core-rs` / `tofu-engine`
//! with zero `libpython` linkage, plus optional `--features python` bindings.

pub mod cache_settle;
pub mod catalog_sync;
pub mod config;
pub mod contention;
pub mod context_policy;
pub mod conv_affinity;
pub mod discovery;
pub mod dispatch_loop;
pub mod dispatch_policy;
pub mod dispatcher;
pub mod ephemeral;
pub mod failure_policy;
pub mod model_policy;
pub mod outage;
pub mod provider_face;
pub mod quota_recovery;
pub mod quota_watch;
pub mod retry_i18n;
pub mod retry_state;
pub mod rpc;
pub mod slot;
pub mod slot_pool;
pub mod url;

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::PyModule;

    use crate::url::{self, Cidr};

    fn cidrs(values: Vec<String>) -> Vec<Cidr> {
        values
            .iter()
            .filter_map(|value| url::parse_cidr(value))
            .collect()
    }

    #[pyfunction]
    fn hostname(value: &str) -> Option<String> {
        url::hostname(value)
    }

    #[pyfunction]
    fn normalize_base_url(value: &str) -> String {
        url::normalize_base_url(value)
    }

    #[pyfunction]
    fn is_local_endpoint(value: &str, cidrs_value: Vec<String>) -> bool {
        url::is_local_endpoint(value, &cidrs(cidrs_value))
    }

    #[pyfunction]
    fn is_raw_ip_host(value: &str) -> bool {
        url::is_raw_ip_host(value)
    }

    #[pyfunction]
    fn should_bypass_proxy(value: &str, cidrs_value: Vec<String>) -> bool {
        url::should_bypass_proxy(value, &cidrs(cidrs_value))
    }

    #[pyfunction]
    fn is_local_inference(
        protocol: &str,
        credential_kind: &str,
        brand: &str,
        base_url: &str,
        cidrs_value: Vec<String>,
    ) -> bool {
        url::is_local_inference(
            protocol,
            credential_kind,
            brand,
            base_url,
            &cidrs(cidrs_value),
        )
    }

    #[pymodule]
    fn tofu_llm_dispatch(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(hostname, module)?)?;
        module.add_function(wrap_pyfunction!(normalize_base_url, module)?)?;
        module.add_function(wrap_pyfunction!(is_local_endpoint, module)?)?;
        module.add_function(wrap_pyfunction!(is_raw_ip_host, module)?)?;
        module.add_function(wrap_pyfunction!(should_bypass_proxy, module)?)?;
        module.add_function(wrap_pyfunction!(is_local_inference, module)?)?;
        Ok(())
    }
}
