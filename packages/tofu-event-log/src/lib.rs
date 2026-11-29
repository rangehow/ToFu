//! Durable task-event read helpers, ported from `lib/tasks_pkg/event_log.py`.

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::{PyDict, PyList};

    fn int_value(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<i64> {
        py.import("builtins")?
            .getattr("int")?
            .call1((value,))?
            .extract()
    }

    /// Page `event.list` until the requested count or the stream end.
    ///
    /// Python keeps the storage client and the envelope authority: `query`
    /// performs the durable read and `check_readable` returns `'ok'` for a
    /// payload this build can fold. Unreadable rows are skipped, exactly like
    /// the oracle; an exception from either callback propagates unchanged.
    #[pyfunction]
    pub fn read_event_rows<'py>(
        py: Python<'py>,
        task_id: &str,
        since_event_id: &Bound<'py, PyAny>,
        limit: &Bound<'py, PyAny>,
        query: &Bound<'py, PyAny>,
        check_readable: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let out = PyList::empty(py);
        if task_id.is_empty() {
            return Ok(out);
        }
        let requested = match int_value(py, limit) {
            Ok(value) => value.clamp(1, 100_000),
            Err(_) => 10_000,
        };
        let mut after = if since_event_id.is_none() {
            -1
        } else {
            int_value(py, since_event_id)?
        };
        loop {
            let remaining = requested - out.len() as i64;
            if remaining <= 0 {
                break;
            }
            let page_limit = remaining.min(1000);
            let payload = PyDict::new(py);
            payload.set_item("task_id", task_id)?;
            payload.set_item("after_sequence", after)?;
            payload.set_item("limit", page_limit)?;
            let rows = query.call1(("event.list", payload))?;
            if !rows.is_truthy()? {
                break;
            }
            let row_count = rows.len()?;
            if row_count == 0 {
                break;
            }
            for row in rows.try_iter()? {
                let row = row?;
                let payload = match row.get_item("event") {
                    Ok(value) if value.is_truthy()? => value,
                    _ => PyDict::new(py).into_any(),
                };
                let readable = check_readable.call1((&payload,))?;
                if readable.eq("ok")? {
                    let sequence = match row.get_item("sequence") {
                        Ok(value) => value,
                        Err(_) => 0i64.into_pyobject(py)?.into_any(),
                    };
                    let record = PyDict::new(py);
                    record.set_item("event_id", int_value(py, &sequence)?)?;
                    record.set_item("payload", payload)?;
                    out.append(record)?;
                }
            }
            let last = rows.get_item(row_count - 1)?;
            let sequence = match last.get_item("sequence") {
                Ok(value) => value,
                Err(_) => after.into_pyobject(py)?.into_any(),
            };
            after = int_value(py, &sequence)?;
            if (row_count as i64) < page_limit {
                break;
            }
        }
        Ok(out)
    }

    fn empty_bounds<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let bounds = PyDict::new(py);
        bounds.set_item("retained_count", 0)?;
        bounds.set_item("base_cursor", 0)?;
        bounds.set_item("next_cursor", 0)?;
        Ok(bounds)
    }

    #[pyfunction]
    pub fn read_event_bounds<'py>(
        py: Python<'py>,
        task_id: &str,
        query: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        if task_id.is_empty() {
            return empty_bounds(py);
        }
        let payload = PyDict::new(py);
        payload.set_item("task_id", task_id)?;
        let raw = query.call1(("event.bounds", payload))?;
        if !raw.is_truthy()? {
            return empty_bounds(py);
        }
        let retained_count = match raw.get_item("retained_count") {
            Ok(value) if value.is_truthy()? => int_value(py, &value)?.max(0),
            _ => 0,
        };
        if retained_count == 0 {
            return empty_bounds(py);
        }
        let base_cursor = match raw.get_item("base_cursor") {
            Ok(value) if value.is_truthy()? => int_value(py, &value)?.max(0),
            _ => 0,
        };
        let next_cursor = match raw.get_item("next_cursor") {
            Ok(value) if value.is_truthy()? => int_value(py, &value)?,
            _ => 0,
        }
        .max(base_cursor + 1);
        let bounds = PyDict::new(py);
        bounds.set_item("retained_count", retained_count)?;
        bounds.set_item("base_cursor", base_cursor)?;
        bounds.set_item("next_cursor", next_cursor)?;
        Ok(bounds)
    }

    #[pyfunction]
    pub fn has_terminal_event(
        py: Python<'_>,
        task_id: &str,
        query: &Bound<'_, PyAny>,
        terminal_types: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        if task_id.is_empty() {
            return Ok(false);
        }
        let payload = PyDict::new(py);
        payload.set_item("task_id", task_id)?;
        let row = query.call1(("event.latest", payload))?;
        if !row.is_truthy()? {
            return Ok(false);
        }
        let event = match row.get_item("event") {
            Ok(value) if value.is_truthy()? => value,
            _ => PyDict::new(py).into_any(),
        };
        let event_type = match event.get_item("type") {
            Ok(value) => value,
            Err(_) => py.None().into_bound(py),
        };
        terminal_types
            .call_method1("__contains__", (event_type,))?
            .is_truthy()
    }

    #[pymodule]
    fn tofu_event_log(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(read_event_rows, module)?)?;
        module.add_function(wrap_pyfunction!(read_event_bounds, module)?)?;
        module.add_function(wrap_pyfunction!(has_terminal_event, module)?)?;
        Ok(())
    }
}
