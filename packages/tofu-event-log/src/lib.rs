//! Durable task-event read helpers, ported from `lib/tasks_pkg/event_log.py`.

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::{PyBool, PyByteArray, PyBytes, PyDict, PyInt, PyList, PyString, PyTuple};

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

    fn copy_container<'py>(
        py: Python<'py>,
        name: &str,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        py.import("builtins")?.getattr(name)?.call1((value,))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn build_event_append<'py>(
        py: Python<'py>,
        task_id: &str,
        sequence: &Bound<'py, PyAny>,
        event: &Bound<'py, PyAny>,
        require_live: &Bound<'py, PyAny>,
        worker_claim: &Bound<'py, PyAny>,
        user_id: &Bound<'py, PyAny>,
        event_max_bytes: i64,
        canonical_json: &Bound<'py, PyAny>,
    ) -> PyResult<(
        bool,
        String,
        Bound<'py, PyBytes>,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    )> {
        let empty = PyBytes::new(py, b"");
        let payload = PyDict::new(py);
        payload.set_item("task_id", task_id)?;
        payload.set_item("sequence", int_value(py, sequence)?)?;
        payload.set_item("event", event)?;
        if !require_live.is_none() {
            payload.set_item(
                "require_attempts_live",
                copy_container(py, "list", require_live)?,
            )?;
        }
        if !worker_claim.is_none() {
            payload.set_item("worker_claim", copy_container(py, "dict", worker_claim)?)?;
        }
        if !user_id.is_none() {
            payload.set_item("user_id", user_id)?;
        }
        let encoded = canonical_json.call1((&payload,))?;
        let encoded = encoded.cast::<PyBytes>()?;
        let wire_bytes = encoded.as_bytes().len() as i64;
        if wire_bytes > event_max_bytes {
            return Ok((
                false,
                "Storage event exceeds the batch frame budget".to_owned(),
                empty,
                0,
                0,
                0,
                0,
                0,
                0,
            ));
        }
        let envelope = PyDict::new(py);
        for (key, value) in payload.iter() {
            envelope.set_item(key, value)?;
        }
        envelope.set_item("event", py.None())?;
        let raw_event_json_bytes = match canonical_json.call1((&envelope,)) {
            Ok(value) => match value.cast::<PyBytes>() {
                Ok(value) => (wire_bytes - value.as_bytes().len() as i64 + 4).max(0),
                Err(_) => wire_bytes,
            },
            Err(_) => wire_bytes,
        };
        let task_id_bytes = task_id.len() as i64;
        let (logical_type_bytes, event_type_bytes) = if let Ok(dict) = event.cast::<PyDict>() {
            match dict.get_item("type")? {
                Some(value) if value.is_instance_of::<PyString>() => {
                    let text = value.extract::<String>()?;
                    let short: String = text.chars().take(128).collect();
                    let length = short.len() as i64;
                    if length > 0 {
                        (length, length)
                    } else {
                        (0, 10)
                    }
                }
                _ => (0, 10),
            }
        } else {
            (512, 512)
        };
        Ok((
            true,
            String::new(),
            encoded.clone(),
            wire_bytes,
            wire_bytes + 1024 + 256,
            raw_event_json_bytes,
            task_id_bytes,
            event_type_bytes,
            logical_type_bytes,
        ))
    }

    #[pyfunction]
    pub fn plan_event_batch(
        pending: &Bound<'_, PyAny>,
        max_batch: i64,
        max_batch_bytes: i64,
        composition_capacity: &Bound<'_, PyAny>,
        estimate_cost: &Bound<'_, PyAny>,
    ) -> PyResult<(i64, i64, i64)> {
        let has_composition = !composition_capacity.is_none();
        let capacity = if has_composition {
            composition_capacity.extract::<i64>()?
        } else {
            0
        };
        let mut count = 0i64;
        let mut batch_bytes = 0i64;
        let mut composition_bytes = 0i64;
        for candidate in pending.try_iter()? {
            let candidate = candidate?;
            let payload = candidate.getattr("payload")?;
            let is_barrier = payload.is_none();
            let wire_bytes = candidate.getattr("wire_bytes")?.extract::<i64>()?;
            let candidate_cost = if is_barrier || !has_composition {
                0
            } else {
                estimate_cost
                    .call1((
                        candidate.getattr("raw_event_json_bytes")?,
                        candidate.getattr("task_id_bytes")?,
                        candidate.getattr("event_type_bytes")?,
                        candidate.getattr("logical_type_bytes")?,
                    ))?
                    .extract::<i64>()?
            };
            if !is_barrier
                && count > 0
                && (batch_bytes + wire_bytes > max_batch_bytes
                    || (has_composition && composition_bytes + candidate_cost > capacity))
            {
                break;
            }
            count += 1;
            batch_bytes += wire_bytes;
            composition_bytes += candidate_cost;
            if is_barrier {
                break;
            }
            if count >= max_batch {
                break;
            }
        }
        Ok((count, batch_bytes, composition_bytes))
    }

    #[pyfunction]
    #[allow(clippy::type_complexity)]
    pub fn classify_event_batch_response<'py>(
        py: Python<'py>,
        response: &Bound<'py, PyAny>,
        expected_len: usize,
    ) -> PyResult<(
        &'static str,
        String,
        Bound<'py, PyList>,
        i64,
        i64,
        Bound<'py, PyList>,
    )> {
        let empty = PyList::empty(py);
        let Ok(response) = response.cast::<PyDict>() else {
            return Ok((
                "error",
                "Storage event batch response is invalid".to_owned(),
                empty,
                0,
                0,
                PyList::empty(py),
            ));
        };
        let results = match response.get_item("results")? {
            Some(value) if value.is_truthy()? => value,
            _ => PyList::empty(py).into_any(),
        };
        let Ok(results) = results.cast::<PyList>() else {
            return Ok((
                "error",
                "Storage event batch response length mismatch".to_owned(),
                empty,
                0,
                0,
                PyList::empty(py),
            ));
        };
        if results.len() != expected_len {
            return Ok((
                "error",
                "Storage event batch response length mismatch".to_owned(),
                empty,
                0,
                0,
                PyList::empty(py),
            ));
        }
        let stale = PyList::empty(py);
        for (index, result) in results.iter().enumerate() {
            if let Ok(result) = result.cast::<PyDict>() {
                if let Some(reason) = result.get_item("rejected")? {
                    if reason.extract::<String>().ok().as_deref() == Some("attempt_not_live") {
                        stale.append(index)?;
                    }
                }
            }
        }
        let inserted = match response.get_item("inserted")? {
            Some(value) if value.is_truthy()? => int_value(py, &value)?,
            _ => 0,
        };
        let deduplicated = match response.get_item("deduplicated")? {
            Some(value) if value.is_truthy()? => int_value(py, &value)?,
            _ => 0,
        };
        Ok((
            "ok",
            String::new(),
            results.clone(),
            inserted,
            deduplicated,
            stale,
        ))
    }

    fn truncated_text(value: &Bound<'_, PyAny>, limit: usize) -> PyResult<Option<String>> {
        if !value.is_instance_of::<PyString>() {
            return Ok(None);
        }
        let text = value.str()?.to_string_lossy().into_owned();
        Ok(Some(text.chars().take(limit).collect()))
    }

    fn exact_true_value(value: Option<Bound<'_, PyAny>>) -> bool {
        value.is_some_and(|value| {
            value.is_instance_of::<PyBool>() && value.is_truthy().unwrap_or(false)
        })
    }

    #[pyfunction]
    #[allow(clippy::type_complexity)]
    pub fn capture_event_batch_failure<'py>(
        py: Python<'py>,
        ordinal: i64,
        error: &Bound<'py, PyAny>,
        storage_error_type: &Bound<'py, PyAny>,
        error_codes: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyTuple>> {
        let is_storage = error.is_instance(storage_error_type)?;
        let (code, message, retryable, retry_after, operation_id, not_dispatched) = if is_storage {
            let mut code = "database_internal".to_owned();
            if let Ok(value) = error.getattr("code") {
                if value.is_instance_of::<PyString>() {
                    let text = value.str()?.to_string_lossy().into_owned();
                    let known = error_codes
                        .call_method1("__contains__", (text.as_str(),))?
                        .is_truthy()?;
                    if known {
                        code = text;
                    }
                }
            }
            let message = match error.getattr("message") {
                Ok(value) => truncated_text(&value, 1024)?
                    .unwrap_or_else(|| "Storage event prefix persistence failed".to_owned()),
                Err(_) => "Storage event prefix persistence failed".to_owned(),
            };
            let operation_id = match error.getattr("operation_id") {
                Ok(value) => truncated_text(&value, 128)?.unwrap_or_default(),
                Err(_) => String::new(),
            };
            let retry_after = match error.getattr("retry_after_ms") {
                Ok(value)
                    if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() =>
                {
                    match value.extract::<i128>() {
                        Ok(number) if (0..(1i128 << 63)).contains(&number) => Some(number as i64),
                        _ => None,
                    }
                }
                _ => None,
            };
            (
                code,
                message,
                exact_true_value(error.getattr("retryable").ok()),
                retry_after,
                operation_id,
                exact_true_value(error.getattr("request_not_dispatched").ok()),
            )
        } else {
            (
                "database_internal".to_owned(),
                "Storage event batch failed".to_owned(),
                false,
                None,
                String::new(),
                false,
            )
        };
        let values: Vec<Bound<'py, PyAny>> = vec![
            ordinal.into_pyobject(py)?.into_any(),
            code.into_pyobject(py)?.into_any(),
            message.into_pyobject(py)?.into_any(),
            retryable.into_pyobject(py)?.to_owned().into_any(),
            match retry_after {
                Some(value) => value.into_pyobject(py)?.into_any(),
                None => py.None().into_bound(py),
            },
            operation_id.into_pyobject(py)?.into_any(),
            not_dispatched.into_pyobject(py)?.to_owned().into_any(),
        ];
        PyTuple::new(py, values)
    }

    fn tuple_ordinal(value: &Bound<'_, PyAny>) -> PyResult<i64> {
        value.get_item(0)?.extract()
    }

    #[pyfunction]
    pub fn select_earliest_failure<'py>(
        current: &Bound<'py, PyAny>,
        candidate: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyTuple>>> {
        let ordinal = tuple_ordinal(candidate)?;
        if ordinal == 0 {
            return Ok(if current.is_none() {
                None
            } else {
                Some(current.cast::<PyTuple>()?.clone())
            });
        }
        if current.is_none() {
            return Ok(Some(candidate.cast::<PyTuple>()?.clone()));
        }
        let current_tuple = current.cast::<PyTuple>()?;
        let current_ordinal = tuple_ordinal(current)?;
        if ordinal < current_ordinal {
            Ok(Some(candidate.cast::<PyTuple>()?.clone()))
        } else {
            Ok(Some(current_tuple.clone()))
        }
    }

    #[pyfunction]
    pub fn barrier_failure<'py>(
        prefix: &Bound<'py, PyAny>,
        barrier_prefix_ordinal: i64,
    ) -> PyResult<Option<Bound<'py, PyTuple>>> {
        if prefix.is_none() {
            return Ok(None);
        }
        let prefix = prefix.cast::<PyTuple>()?;
        let ordinal = tuple_ordinal(prefix)?;
        if ordinal <= barrier_prefix_ordinal {
            Ok(Some(prefix.clone()))
        } else {
            Ok(None)
        }
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn build_storage_request_frame<'py>(
        py: Python<'py>,
        kind: &str,
        operation: &str,
        payload: &Bound<'py, PyAny>,
        token: &str,
        command_id: &Bound<'py, PyAny>,
        priority: &str,
        deadline_unix_ms: i64,
        pooled: bool,
        request_id: &str,
        protocol_version: &str,
        wire_payload: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let request = PyDict::new(py);
        request.set_item("protocol", protocol_version)?;
        request.set_item("request_id", request_id)?;
        request.set_item("auth", token)?;
        request.set_item("kind", kind)?;
        request.set_item("operation", operation)?;
        request.set_item("payload", wire_payload.call1((payload,))?)?;
        request.set_item("deadline_unix_ms", deadline_unix_ms)?;
        if kind == "command" {
            request.set_item("command_id", command_id)?;
            request.set_item("priority", priority)?;
        }
        if pooled {
            request.set_item("keep_alive", true)?;
        }
        Ok(request)
    }

    #[pyfunction]
    pub fn parse_committed_command_result<'py>(
        py: Python<'py>,
        result: &Bound<'py, PyAny>,
        contract: &str,
    ) -> PyResult<(&'static str, String, Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let Ok(mapping) = result.cast::<PyDict>() else {
            return Ok((
                "plain",
                String::new(),
                result.clone(),
                py.None().into_bound(py),
            ));
        };
        let Some(version) = mapping.get_item("_storageCommitContract")? else {
            return Ok((
                "plain",
                String::new(),
                result.clone(),
                py.None().into_bound(py),
            ));
        };
        if version.extract::<String>().ok().as_deref() != Some(contract) {
            return Ok((
                "error",
                "Storage committed-event envelope version mismatch".to_owned(),
                py.None().into_bound(py),
                py.None().into_bound(py),
            ));
        }
        let events = match mapping.get_item("events")? {
            Some(value) => value,
            None => {
                return Ok((
                    "error",
                    "Malformed storage committed-event envelope".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            }
        };
        let Ok(events_list) = events.cast::<PyList>() else {
            return Ok((
                "error",
                "Malformed storage committed-event envelope".to_owned(),
                py.None().into_bound(py),
                py.None().into_bound(py),
            ));
        };
        for event in events_list.iter() {
            if !event.is_instance_of::<PyDict>() {
                return Ok((
                    "error",
                    "Malformed storage committed-event envelope".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            }
        }
        let value = match mapping.get_item("value")? {
            Some(value) => value,
            None => py.None().into_bound(py),
        };
        Ok(("value", String::new(), value, events))
    }

    fn mapping_dict<'py>(py: Python<'py>, value: &Bound<'py, PyAny>) -> Option<Bound<'py, PyDict>> {
        if let Ok(dict) = value.cast::<PyDict>() {
            return Some(dict.clone());
        }
        None.or_else(|| {
            let _ = py;
            None
        })
    }

    #[pyfunction]
    pub fn classify_storage_response<'py>(
        py: Python<'py>,
        response: &Bound<'py, PyAny>,
        request_id: &str,
        protocol_version: &str,
    ) -> PyResult<(&'static str, String, Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let Ok(response) = response.cast::<PyDict>() else {
            return Ok((
                "protocol_error",
                "Storage response correlation failed".to_owned(),
                py.None().into_bound(py),
                py.None().into_bound(py),
            ));
        };
        let protocol = response
            .get_item("protocol")?
            .and_then(|value| value.extract::<String>().ok());
        if protocol.as_deref() != Some(protocol_version) {
            return Ok((
                "protocol_error",
                "Storage protocol version mismatch".to_owned(),
                py.None().into_bound(py),
                py.None().into_bound(py),
            ));
        }
        let correlated = response
            .get_item("request_id")?
            .and_then(|value| value.extract::<String>().ok())
            .as_deref()
            == Some(request_id);
        if !correlated {
            let error = response.get_item("error")?;
            let ok_false = response
                .get_item("ok")?
                .is_some_and(|value| !value.is_truthy().unwrap_or(true));
            let Some(error) = error else {
                return Ok((
                    "protocol_error",
                    "Storage response correlation failed".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            };
            if !ok_false || mapping_dict(py, &error).is_none() {
                return Ok((
                    "protocol_error",
                    "Storage response correlation failed".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            }
            let error = mapping_dict(py, &error).unwrap();
            let operation_id = error
                .get_item("operation_id")?
                .and_then(|value| value.extract::<String>().ok())
                .unwrap_or_default();
            if operation_id.is_empty() {
                error.set_item("operation_id", request_id)?;
            }
            return Ok((
                "error",
                String::new(),
                py.None().into_bound(py),
                error.into_any(),
            ));
        }
        let ok = response
            .get_item("ok")?
            .is_some_and(|value| value.is_truthy().unwrap_or(false));
        if !ok {
            let Some(error) = response.get_item("error")? else {
                return Ok((
                    "protocol_error",
                    "Malformed storage error response".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            };
            if mapping_dict(py, &error).is_none() {
                return Ok((
                    "protocol_error",
                    "Malformed storage error response".to_owned(),
                    py.None().into_bound(py),
                    py.None().into_bound(py),
                ));
            }
            return Ok(("error", String::new(), py.None().into_bound(py), error));
        }
        let value = match response.get_item("result")? {
            Some(value) => value,
            None => py.None().into_bound(py),
        };
        Ok(("result", String::new(), value, py.None().into_bound(py)))
    }

    #[pyfunction]
    pub fn storage_rpc_attempt<'py>(
        py: Python<'py>,
        request: &Bound<'py, PyAny>,
        request_id: &str,
        timeout: f64,
        send_recv: &Bound<'py, PyAny>,
        timeout_types: &Bound<'py, PyAny>,
        protocol_version: &str,
    ) -> PyResult<(&'static str, String, Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let response = match send_recv.call1((request, timeout)) {
            Ok(response) => response,
            Err(error) => {
                let value = error.value(py);
                if value.is_instance(timeout_types)? {
                    return Ok((
                        "timeout",
                        String::new(),
                        py.None().into_bound(py),
                        py.None().into_bound(py),
                    ));
                }
                let os_error = py.import("builtins")?.getattr("OSError")?;
                if value.is_instance(&os_error)? {
                    return Ok((
                        "unavailable",
                        String::new(),
                        py.None().into_bound(py),
                        py.None().into_bound(py),
                    ));
                }
                return Err(error);
            }
        };
        let (status, message, value, error_payload) =
            classify_storage_response(py, &response, request_id, protocol_version)?;
        if status == "protocol_error" {
            return Ok(("protocol", message, value, error_payload));
        }
        Ok((status, message, value, error_payload))
    }

    fn recv_exact(
        py: Python<'_>,
        sock: &Bound<'_, PyAny>,
        size: usize,
    ) -> PyResult<Option<Vec<u8>>> {
        let mut data = Vec::with_capacity(size);
        while data.len() < size {
            let remaining = size - data.len();
            let chunk = PyByteArray::new(py, &vec![0u8; remaining]);
            let read = sock
                .call_method1("recv_into", (&chunk, remaining))?
                .extract::<usize>()?;
            if read == 0 {
                return Ok(None);
            }
            let bytes = chunk.to_vec();
            data.extend_from_slice(&bytes[..read.min(bytes.len())]);
        }
        Ok(Some(data))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn storage_socket_exchange<'py>(
        py: Python<'py>,
        sock: &Bound<'py, PyAny>,
        request: &Bound<'py, PyAny>,
        socket_timeout: f64,
        max_frame_bytes: u32,
        before_payload: &Bound<'py, PyAny>,
        decode_json: &Bound<'py, PyAny>,
    ) -> PyResult<(&'static str, String, Bound<'py, PyAny>)> {
        let request = request.cast::<PyBytes>()?;
        sock.call_method1("settimeout", (socket_timeout,))?;
        sock.call_method1("sendall", (request,))?;
        let Some(header) = recv_exact(py, sock, 4)? else {
            return Ok((
                "unavailable",
                "Storage connection closed mid-frame".to_owned(),
                py.None().into_bound(py),
            ));
        };
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        if size == 0 || size > max_frame_bytes {
            return Ok((
                "protocol",
                "Invalid storage frame length".to_owned(),
                py.None().into_bound(py),
            ));
        }
        before_payload.call1((size,))?;
        let Some(body) = recv_exact(py, sock, size as usize)? else {
            return Ok((
                "unavailable",
                "Storage connection closed mid-frame".to_owned(),
                py.None().into_bound(py),
            ));
        };
        match decode_json.call1((PyBytes::new(py, &body),)) {
            Ok(value) if value.is_instance_of::<PyDict>() => Ok(("response", String::new(), value)),
            Ok(_) => Ok((
                "protocol",
                "Storage frame must be an object".to_owned(),
                py.None().into_bound(py),
            )),
            Err(_) => Ok((
                "protocol",
                "Invalid storage frame JSON".to_owned(),
                py.None().into_bound(py),
            )),
        }
    }

    fn attr_truthy(value: &Bound<'_, PyAny>, name: &str) -> bool {
        value
            .getattr(name)
            .ok()
            .is_some_and(|item| item.is_truthy().unwrap_or(false))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn run_storage_retry_loop<'py>(
        py: Python<'py>,
        kind: &str,
        attempts: usize,
        stop_at: f64,
        attempt: &Bound<'py, PyAny>,
        now: &Bound<'py, PyAny>,
        sleep: &Bound<'py, PyAny>,
        cancelled: &Bound<'py, PyAny>,
        on_retry: &Bound<'py, PyAny>,
        on_exhausted: &Bound<'py, PyAny>,
        on_error: &Bound<'py, PyAny>,
        on_cancelled: &Bound<'py, PyAny>,
        storage_error_type: &Bound<'py, PyAny>,
        retryable_codes: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let read_replay_safe = matches!(kind, "query" | "health" | "metrics");
        for index in 0..attempts {
            match attempt.call1((index,)) {
                Ok(result) => return Ok(result),
                Err(error) => {
                    if !error.value(py).is_instance(storage_error_type)? {
                        return Err(error);
                    }
                    if cancelled.call0()?.is_truthy()? {
                        on_cancelled.call0()?;
                        return Err(error);
                    }
                    let value = error.value(py);
                    let code = value
                        .getattr("code")
                        .ok()
                        .and_then(|code| code.extract::<String>().ok())
                        .unwrap_or_default();
                    let retryable = attr_truthy(value, "retryable");
                    let not_dispatched = attr_truthy(value, "request_not_dispatched");
                    let retry_classified = retryable
                        && retryable_codes
                            .call_method1("__contains__", (code.as_str(),))?
                            .is_truthy()?;
                    let command_replay_safe = kind == "command" && not_dispatched;
                    let replay_safe = read_replay_safe || command_replay_safe;
                    let exhausted = index + 1 >= attempts;
                    if !retry_classified || !replay_safe || exhausted {
                        if command_replay_safe && retry_classified && exhausted {
                            on_exhausted.call0()?;
                        }
                        on_error.call1((code,))?;
                        return Err(error);
                    }
                    let remaining = stop_at - now.call0()?.extract::<f64>()?;
                    if remaining <= 0.05 {
                        if command_replay_safe {
                            on_exhausted.call0()?;
                        }
                        on_error.call1((code,))?;
                        return Err(error);
                    }
                    let retry_after = value
                        .getattr("retry_after_ms")
                        .ok()
                        .and_then(|value| value.extract::<i64>().ok())
                        .unwrap_or(50);
                    let delay = (retry_after.max(0) as f64 / 1000.0).min(remaining);
                    if command_replay_safe {
                        on_retry.call1((index, attempts, delay, code.clone()))?;
                    }
                    sleep.call1((delay, index, attempts, code, value.clone()))?;
                }
            }
        }
        Err(pyo3::exceptions::PyRuntimeError::new_err(
            "Storage retry loop exited unexpectedly",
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
        module.add_function(wrap_pyfunction!(build_event_append, module)?)?;
        module.add_function(wrap_pyfunction!(plan_event_batch, module)?)?;
        module.add_function(wrap_pyfunction!(classify_event_batch_response, module)?)?;
        module.add_function(wrap_pyfunction!(capture_event_batch_failure, module)?)?;
        module.add_function(wrap_pyfunction!(select_earliest_failure, module)?)?;
        module.add_function(wrap_pyfunction!(barrier_failure, module)?)?;
        module.add_function(wrap_pyfunction!(build_storage_request_frame, module)?)?;
        module.add_function(wrap_pyfunction!(parse_committed_command_result, module)?)?;
        module.add_function(wrap_pyfunction!(classify_storage_response, module)?)?;
        module.add_function(wrap_pyfunction!(storage_rpc_attempt, module)?)?;
        module.add_function(wrap_pyfunction!(storage_socket_exchange, module)?)?;
        module.add_function(wrap_pyfunction!(run_storage_retry_loop, module)?)?;
        Ok(())
    }
}
