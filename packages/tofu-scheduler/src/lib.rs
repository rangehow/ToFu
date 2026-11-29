//! Scheduler cron helpers, byte-identical to `lib/scheduler/cron.py`.

pub mod cron;

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::PyModule;

    use crate::cron;

    #[pyfunction]
    fn cron_matches(
        expression: &str,
        minute: i32,
        hour: i32,
        day: i32,
        month: i32,
        weekday: i32,
    ) -> PyResult<bool> {
        cron::cron_matches_fields(expression, minute, hour, day, month, weekday)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn describe_cron(expression: &str) -> String {
        cron::describe_cron(expression)
    }

    #[pymodule]
    fn tofu_scheduler(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(cron_matches, module)?)?;
        module.add_function(wrap_pyfunction!(describe_cron, module)?)?;
        Ok(())
    }
}
