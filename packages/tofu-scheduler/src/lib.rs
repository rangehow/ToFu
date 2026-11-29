//! Scheduler cron helpers, byte-identical to `lib/scheduler/cron.py`.

pub mod calendar;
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

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    fn next_after(
        expression: &str,
        timezone: &str,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        microsecond: u32,
    ) -> PyResult<Option<crate::calendar::UtcParts>> {
        crate::calendar::next_after(
            expression,
            timezone,
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn latest_between(
        expression: &str,
        timezone: &str,
        after: crate::calendar::UtcParts,
        through: crate::calendar::UtcParts,
    ) -> PyResult<Option<crate::calendar::UtcParts>> {
        crate::calendar::latest_between(expression, timezone, after, through)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn due_slot(
        expression: &str,
        timezone: &str,
        after: crate::calendar::UtcParts,
        now: crate::calendar::UtcParts,
        catch_up: &str,
    ) -> PyResult<Option<crate::calendar::UtcParts>> {
        crate::calendar::due_slot(expression, timezone, after, now, catch_up)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pymodule]
    fn tofu_scheduler(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(cron_matches, module)?)?;
        module.add_function(wrap_pyfunction!(describe_cron, module)?)?;
        module.add_function(wrap_pyfunction!(next_after, module)?)?;
        module.add_function(wrap_pyfunction!(latest_between, module)?)?;
        module.add_function(wrap_pyfunction!(due_slot, module)?)?;
        Ok(())
    }
}
