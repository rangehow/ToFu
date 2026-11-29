//! Rust URL locality helpers for LLM dispatch.
//!
//! `lib/llm_dispatch/discovery/_url.py` keeps the environment and CIDR cache;
//! this crate owns the ASCII URL host parsing and CPython-compatible address
//! classification. `lib/model_routing/serving_locality.py` delegates its
//! fallback decision through the same module.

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
