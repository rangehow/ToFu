//! Durable task-event read helpers, ported from `lib/tasks_pkg/event_log.py`.

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::{PyDict, PyList, PyString};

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

    #[pyfunction]
    pub fn append_input_error(
        task_id: &Bound<'_, PyAny>,
        event_id: &Bound<'_, PyAny>,
        event: &Bound<'_, PyAny>,
    ) -> PyResult<Option<&'static str>> {
        if !task_id.is_truthy()? {
            return Ok(Some("task_id is required for durable events"));
        }
        if event_id.is_none() {
            return Ok(Some(
                "event_id is required; TaskRuntime owns sequence allocation",
            ));
        }
        if !event.is_instance_of::<PyDict>() {
            return Ok(Some("durable task events must be objects"));
        }
        Ok(None)
    }

    #[pyfunction]
    pub fn normalize_require_attempts_live<'py>(
        py: Python<'py>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<(bool, Option<Bound<'py, PyList>>, &'static str)> {
        if value.is_none() {
            return Ok((true, None, ""));
        }
        let mut ids = Vec::new();
        for item in value.try_iter()? {
            ids.push(item?);
        }
        let invalid = !(1..=2).contains(&ids.len())
            || ids.iter().any(|item| {
                !item.is_instance_of::<PyString>()
                    || item
                        .len()
                        .map(|length| !(1..=128).contains(&length))
                        .unwrap_or(true)
            });
        if invalid {
            return Ok((
                false,
                None,
                "require_attempts_live must be 1-2 attempt ids of <=128 chars",
            ));
        }
        let result = PyList::empty(py);
        for item in ids {
            result.append(item)?;
        }
        Ok((true, Some(result), ""))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn build_append_request<'py>(
        py: Python<'py>,
        task_id: &Bound<'py, PyAny>,
        event_id: &Bound<'py, PyAny>,
        projected: &Bound<'py, PyAny>,
        require_live: &Bound<'py, PyAny>,
        worker_claim: &Bound<'py, PyAny>,
        user_id: &Bound<'py, PyAny>,
        batch_timeout: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyDict>, Bound<'py, PyDict>)> {
        let task_id = task_id.str()?;
        let sequence = int_value(py, event_id)?;
        let batch = PyDict::new(py);
        batch.set_item("task_id", task_id.clone())?;
        batch.set_item("sequence", sequence)?;
        batch.set_item("event", projected)?;
        batch.set_item("wait", true)?;
        batch.set_item("timeout", batch_timeout)?;
        batch.set_item("require_attempts_live", require_live)?;
        if !worker_claim.is_none() {
            batch.set_item("worker_claim", worker_claim)?;
        }
        if !user_id.is_none() {
            batch.set_item("user_id", user_id)?;
        }
        let single = PyDict::new(py);
        single.set_item("task_id", task_id.clone())?;
        single.set_item("sequence", sequence)?;
        single.set_item("event", projected)?;
        if !require_live.is_none() {
            single.set_item("require_attempts_live", require_live)?;
        }
        if !worker_claim.is_none() {
            single.set_item("worker_claim", worker_claim)?;
        }
        if !user_id.is_none() {
            single.set_item("user_id", user_id)?;
        }
        Ok((batch, single))
    }

    #[pyfunction]
    pub fn append_rejection_reason(
        py: Python<'_>,
        result: &Bound<'_, PyAny>,
    ) -> PyResult<Option<String>> {
        if !result.is_instance_of::<PyDict>() {
            return Ok(None);
        }
        let reason = match result.get_item("rejected") {
            Ok(value) => value,
            Err(_) => return Ok(None),
        };
        if reason.is_none() {
            return Ok(None);
        }
        let Ok(reason_text) = reason.extract::<String>() else {
            return Ok(None);
        };
        if matches!(
            reason_text.as_str(),
            "attempt_not_live" | "worker_claim_stale"
        ) {
            return Ok(Some(reason_text));
        }
        let _ = py;
        Ok(None)
    }

    #[pyfunction]
    pub fn append_stale_message(
        task_id: &Bound<'_, PyAny>,
        event_id: &Bound<'_, PyAny>,
        reason: &str,
    ) -> PyResult<String> {
        let task = task_id.str()?.to_string_lossy().into_owned();
        let prefix: String = task.chars().take(8).collect();
        Ok(format!(
            "event {} for task {prefix} rejected: publication refused: {reason}",
            event_id.str()?.to_string_lossy()
        ))
    }

    #[pymodule]
    fn tofu_event_log(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(read_event_rows, module)?)?;
        module.add_function(wrap_pyfunction!(read_event_bounds, module)?)?;
        module.add_function(wrap_pyfunction!(has_terminal_event, module)?)?;
        module.add_function(wrap_pyfunction!(append_input_error, module)?)?;
        module.add_function(wrap_pyfunction!(normalize_require_attempts_live, module)?)?;
        module.add_function(wrap_pyfunction!(build_append_request, module)?)?;
        module.add_function(wrap_pyfunction!(append_rejection_reason, module)?)?;
        module.add_function(wrap_pyfunction!(append_stale_message, module)?)?;
        Ok(())
    }
}
