//! Pure-Rust Turn lifecycle, projection, batch state machine, and conversation
//! domain engine (`tofu_turn_lifecycle`).

pub mod batch;
pub mod commitments;
pub mod continuation;
pub mod conversations_ext;
pub mod deliverables;
pub mod diagnostic;
pub mod domain_batch2_ops;
pub mod error;
pub mod folders;
pub mod mailbox_progress_ops;
pub mod progress;
pub mod project_domain;
pub mod project_mailbox_write;
pub mod projection;
pub mod restart_session;
pub mod review_loops;
pub mod rpc;
pub mod search_title;
pub mod secrets;
pub mod task_history;
pub mod text;
pub mod turn_ops;

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::{PyAny, PyBool, PyDict, PyInt, PyList, PyString, PyTuple};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::text;

    const FRAME_LIMIT_FRAGMENT: &str = "frame exceeds the size limit";
    const SETTLEABLE_BUDGET_REFUSAL: &str =
        "Turn reconstructed state exceeds its settleable snapshot budget";

    fn get_or_none<'py>(
        value: &Bound<'py, PyAny>,
        key: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        if let Ok(dict) = value.cast::<PyDict>() {
            dict.get_item(key)
        } else {
            let result = value.call_method1("get", (key,))?;
            if result.is_none() {
                Ok(None)
            } else {
                Ok(Some(result))
            }
        }
    }

    fn empty_text(py: Python<'_>) -> Bound<'_, PyAny> {
        PyString::new(py, "").into_any()
    }

    #[pyfunction]
    pub fn delta_text_fields<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let owns_visible_run_turns = match get_or_none(task, "_turnVisibleRunTurnIds")? {
            Some(value) => value.is_truthy()?,
            None => false,
        };
        if owns_visible_run_turns {
            let content = get_or_none(previous, "content")?.unwrap_or_else(|| empty_text(py));
            let thinking = get_or_none(previous, "thinking")?.unwrap_or_else(|| empty_text(py));
            return Ok((content, thinking));
        }
        let content = match get_or_none(task, "content")? {
            Some(value) if value.is_truthy()? => value,
            _ => empty_text(py),
        };
        let thinking = match get_or_none(task, "thinking")? {
            Some(value) if !value.is_none() => value,
            _ => get_or_none(previous, "thinking")?.unwrap_or_else(|| empty_text(py)),
        };
        Ok((content, thinking))
    }

    #[pyfunction]
    pub fn later_turn_preview(projection: &Bound<'_, PyAny>) -> PyResult<String> {
        let Some(content) = get_or_none(projection, "content")? else {
            return Ok(String::new());
        };
        let Ok(content) = content.extract::<String>() else {
            return Ok(String::new());
        };
        Ok(text::later_turn_preview(&content))
    }

    fn copy_dict<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        let dict = value.cast::<PyDict>()?;
        let copy = PyDict::new(value.py());
        for (key, item) in dict.iter() {
            copy.set_item(key, item)?;
        }
        Ok(copy)
    }

    #[pyfunction]
    pub fn projection_injection_records<'py>(
        py: Python<'py>,
        records: &Bound<'py, PyAny>,
        channel: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Ok(records) = records.cast::<PyList>() else {
            return Ok(records.clone());
        };
        let projected = PyList::empty(py);
        let mut claimed: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for record in records.iter() {
            let Some(item) = record.cast::<PyDict>().ok() else {
                projected.append(&record)?;
                continue;
            };
            let copy = copy_dict(&record)?;
            let round_token = match item.get_item("round")? {
                Some(value)
                    if value.is_instance_of::<PyInt>()
                        && !value.is_instance_of::<PyBool>()
                        && value.extract::<i64>().is_ok_and(|number| number >= 0) =>
                {
                    value.extract::<i64>()?.to_string()
                }
                _ => "unknown".to_owned(),
            };
            let declared = match item.get_item("blockId")? {
                Some(value) => value
                    .extract::<String>()
                    .ok()
                    .map(|value| value.trim().to_owned()),
                None => None,
            };
            let preferred = match declared {
                Some(value) if !value.is_empty() => value,
                _ => format!("injection:{channel}:round-{round_token}"),
            };
            let occurrence = claimed.get(&preferred).copied().unwrap_or(0) + 1;
            claimed.insert(preferred.clone(), occurrence);
            copy.set_item(
                "blockId",
                if occurrence == 1 {
                    preferred
                } else {
                    format!("{preferred}~{occurrence}")
                },
            )?;
            projected.append(copy)?;
        }
        Ok(projected.into_any())
    }

    const PROVENANCE_FIELDS: [(&str, &str); 8] = [
        ("_memoryPrefetch", "memoryPrefetch"),
        ("_mcpLoginHint", "mcpLoginHint"),
        ("_mcpToolsDelta", "mcpToolsDelta"),
        ("_projectPathChange", "projectPathChange"),
        ("_toolCatalogDelta", "toolCatalogDelta"),
        ("_preferencesApplied", "preferencesApplied"),
        ("_preferencesLearned", "preferencesLearned"),
        ("_relatedConversations", "relatedConversations"),
    ];

    #[pyfunction]
    pub fn projection_provenance<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let provenance = if previous.cast::<PyDict>().is_ok() {
            copy_dict(previous)?
        } else {
            PyDict::new(py)
        };
        for (source, target) in PROVENANCE_FIELDS {
            let Some(value) = get_or_none(task, source)? else {
                continue;
            };
            if value.is_none() {
                continue;
            }
            let copied = if value.cast::<PyDict>().is_ok() {
                copy_dict(&value)?.into_any()
            } else if let Ok(rows) = value.cast::<PyList>() {
                let copy = PyList::empty(py);
                for row in rows.iter() {
                    if row.cast::<PyDict>().is_ok() {
                        copy.append(copy_dict(&row)?)?;
                    } else {
                        copy.append(row)?;
                    }
                }
                copy.into_any()
            } else {
                value
            };
            provenance.set_item(target, copied)?;
        }
        let block_present = provenance
            .get_item("blockId")?
            .is_some_and(|value| value.is_truthy().unwrap_or(false));
        if provenance.len() <= usize::from(block_present) {
            return Ok(previous.clone());
        }
        provenance.set_item("blockId", "provenance")?;
        Ok(provenance.into_any())
    }

    const BATCH_KEYS: [&str; 4] = ["batchItem", "batchDone", "batchTotal", "batchOk"];

    #[pyfunction]
    pub fn is_batch_item_progress(event: &Bound<'_, PyAny>) -> PyResult<bool> {
        let Some(kind) = get_or_none(event, "type")? else {
            return Ok(false);
        };
        if kind.extract::<String>().ok().as_deref() != Some("tool_progress") {
            return Ok(false);
        }
        if let Ok(dict) = event.cast::<PyDict>() {
            return Ok(BATCH_KEYS
                .iter()
                .any(|key| dict.contains(key).unwrap_or(false)));
        }
        for key in BATCH_KEYS {
            if event.call_method1("__contains__", (key,))?.is_truthy()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[pyfunction]
    pub fn task_event_projection_is_progress(event: &Bound<'_, PyAny>) -> PyResult<bool> {
        let kind = get_or_none(event, "type")?
            .and_then(|value| value.extract::<String>().ok())
            .unwrap_or_default();
        if kind == "tool_progress" {
            let status = get_or_none(event, "status")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if status || is_batch_item_progress(event)? {
                return Ok(false);
            }
        }
        Ok(matches!(
            kind.as_str(),
            "delta" | "program_output" | "tool_progress"
        ))
    }

    fn dict_without<'py>(
        py: Python<'py>,
        value: &Bound<'py, PyDict>,
        omitted: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let copy = PyDict::new(py);
        for (key, item) in value.iter() {
            if key.extract::<String>().ok().as_deref() != Some(omitted) {
                copy.set_item(key, item)?;
            }
        }
        Ok(copy)
    }

    fn merge_dict<'py>(
        py: Python<'py>,
        left: &Bound<'py, PyDict>,
        right: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let merged = copy_dict(left)?;
        for (key, item) in right.iter() {
            merged.set_item(key, item)?;
        }
        let _ = py;
        Ok(merged)
    }

    #[pyfunction]
    pub fn merge_user_steer_records<'py>(
        py: Python<'py>,
        previous: &Bound<'py, PyAny>,
        local: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Ok(local) = local.cast::<PyList>() else {
            return Ok(local.clone());
        };
        let result = PyList::empty(py);
        if let Ok(old) = previous.cast::<PyList>() {
            for item in old.iter() {
                if item.cast::<PyDict>().is_ok() {
                    result.append(copy_dict(&item)?)?;
                } else {
                    result.append(item)?;
                }
            }
        }
        let mut index_by_id: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (index, item) in result.iter().enumerate() {
            if let Ok(record) = item.cast::<PyDict>() {
                if let Some(block_id) = record
                    .get_item("blockId")?
                    .and_then(|value| value.extract::<String>().ok())
                {
                    if !block_id.is_empty() {
                        index_by_id.insert(block_id, index);
                    }
                }
            }
        }
        for item in local.iter() {
            let Ok(record) = item.cast::<PyDict>() else {
                result.append(item)?;
                continue;
            };
            let stripped = dict_without(py, record, "author")?;
            let block_id = stripped
                .get_item("blockId")?
                .and_then(|value| value.extract::<String>().ok());
            let Some(block_id) = block_id.filter(|value| !value.is_empty()) else {
                result.append(stripped)?;
                continue;
            };
            let Some(index) = index_by_id.get(&block_id).copied() else {
                index_by_id.insert(block_id, result.len());
                result.append(stripped)?;
                continue;
            };
            let current = result.get_item(index)?;
            let current = current.cast::<PyDict>()?;
            let current_state = current
                .get_item("deliveryState")?
                .and_then(|value| value.extract::<String>().ok());
            let next_state = stripped
                .get_item("deliveryState")?
                .and_then(|value| value.extract::<String>().ok());
            let settled =
                |state: &Option<String>| matches!(state.as_deref(), Some("delivered" | "queued"));
            if settled(&current_state) && next_state.as_deref() == Some("pending") {
                continue;
            }
            if settled(&current_state) && settled(&next_state) && current_state != next_state {
                continue;
            }
            result.set_item(index, merge_dict(py, current, &stripped)?)?;
        }
        Ok(result.into_any())
    }

    #[pyfunction]
    pub fn projection_with_committed_steer_authors<'py>(
        py: Python<'py>,
        projection: &Bound<'py, PyAny>,
        authority: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Ok(projection_dict) = projection.cast::<PyDict>() else {
            return Ok(projection.clone());
        };
        let Some(records) = projection_dict.get_item("_userSteerInjects")? else {
            return Ok(projection.clone());
        };
        let Ok(records) = records.cast::<PyList>() else {
            return Ok(projection.clone());
        };
        let mut authors: std::collections::HashMap<String, Bound<'py, PyAny>> =
            std::collections::HashMap::new();
        if let Ok(authority_dict) = authority.cast::<PyDict>() {
            if let Some(Some(stored)) = authority_dict.get_item("_userSteerInjects")?.map(Some) {
                if let Ok(stored) = stored.cast::<PyList>() {
                    for record in stored.iter() {
                        let Ok(record) = record.cast::<PyDict>() else {
                            continue;
                        };
                        if let Some(block_id) = record
                            .get_item("blockId")?
                            .and_then(|value| value.extract::<String>().ok())
                        {
                            if let Some(author) = record.get_item("author")? {
                                authors.insert(block_id, author);
                            }
                        }
                    }
                }
            }
        }
        let kept = PyList::empty(py);
        let mut changed = false;
        for record in records.iter() {
            let Ok(record_dict) = record.cast::<PyDict>() else {
                kept.append(record)?;
                continue;
            };
            let block_id = record_dict
                .get_item("blockId")?
                .and_then(|value| value.extract::<String>().ok());
            let author = block_id.as_ref().and_then(|key| authors.get(key));
            if author.is_none() && record_dict.contains("author")? {
                kept.append(dict_without(py, record_dict, "author")?)?;
                changed = true;
            } else if let Some(author) = author {
                let current = record_dict.get_item("author")?;
                let same = match current {
                    Some(current) => current.eq(author)?,
                    None => false,
                };
                if !same {
                    let copy = copy_dict(&record)?;
                    copy.set_item("author", author)?;
                    kept.append(copy)?;
                    changed = true;
                } else {
                    kept.append(record)?;
                }
            } else {
                kept.append(record)?;
            }
        }
        if !changed {
            return Ok(projection.clone());
        }
        let copy = copy_dict(projection)?;
        copy.set_item("_userSteerInjects", kept)?;
        Ok(copy.into_any())
    }

    fn text_or_empty(value: Option<&Bound<'_, PyAny>>) -> PyResult<String> {
        let Some(value) = value else {
            return Ok(String::new());
        };
        if !value.is_truthy()? {
            return Ok(String::new());
        }
        Ok(value.str()?.to_string_lossy().into_owned())
    }

    fn is_host_file_change(entry: &Bound<'_, PyAny>) -> PyResult<bool> {
        let Ok(entry) = entry.cast::<PyDict>() else {
            return Ok(false);
        };
        if let Some(source) = entry.get_item("source")? {
            if !source.is_none() && source.extract::<String>().ok().as_deref() != Some("local") {
                return Ok(false);
            }
        }
        let root = text_or_empty(entry.get_item("rootPath")?.as_ref())?;
        Ok(!root.starts_with("remote:"))
    }

    #[pyfunction]
    pub fn local_undo_available(files: &Bound<'_, PyAny>, truncated: bool) -> PyResult<bool> {
        if truncated || !files.is_truthy()? {
            return Ok(false);
        }
        for row in files.try_iter()? {
            let row = row?;
            if !is_host_file_change(&row)? {
                return Ok(false);
            }
            let Ok(row_dict) = row.cast::<PyDict>() else {
                return Ok(false);
            };
            if let Some(value) = row_dict.get_item("undoAvailable")? {
                if value.is_instance_of::<PyBool>() && !value.is_truthy()? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    #[pyfunction]
    pub fn file_changes_block<'py>(
        py: Python<'py>,
        task_id: &str,
        projection: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Ok(projection) = projection.cast::<PyDict>() else {
            return Ok(None);
        };
        let Some(modified) = projection.get_item("modifiedFileList")? else {
            return Ok(None);
        };
        let Ok(modified) = modified.cast::<PyList>() else {
            return Ok(None);
        };
        let count = match projection.get_item("modifiedFiles")? {
            Some(value)
                if value.is_instance_of::<PyInt>()
                    && !value.is_instance_of::<PyBool>()
                    && value.extract::<i64>().is_ok_and(|count| count >= 0) =>
            {
                value.extract::<i64>()?
            }
            _ => 0,
        };
        let previous = match projection.get_item("fileChanges")? {
            Some(value) if value.cast::<PyDict>().is_ok() => copy_dict(&value)?,
            _ => PyDict::new(py),
        };
        let next_files = PyList::empty(py);
        for item in modified.iter() {
            if item.cast::<PyDict>().is_ok() {
                next_files.append(copy_dict(&item)?)?;
            } else {
                next_files.append(item)?;
            }
        }
        let truncated = projection
            .get_item("modifiedFilesTruncated")?
            .is_some_and(|value| value.is_truthy().unwrap_or(false));
        let mut same_operation = false;
        if !task_id.is_empty() {
            if let Some(previous_task) = previous.get_item("taskId")? {
                if previous_task.extract::<String>().ok().as_deref() == Some(task_id) {
                    if let Some(previous_files) = previous.get_item("files")? {
                        same_operation = previous_files.eq(&next_files)?;
                    }
                }
            }
        }
        let file_changes = PyDict::new(py);
        file_changes.set_item("blockId", "file-changes")?;
        if !task_id.is_empty() {
            file_changes.set_item("taskId", task_id)?;
        }
        file_changes.set_item("count", count.max(modified.len() as i64))?;
        file_changes.set_item("state", "applied")?;
        file_changes.set_item("files", &next_files)?;
        if !local_undo_available(next_files.as_any(), truncated)? {
            file_changes.set_item("undoAvailable", false)?;
        }
        if truncated {
            file_changes.set_item("truncated", true)?;
        }
        if same_operation {
            for key in ["state", "commandId", "error", "effect"] {
                if let Some(value) = previous.get_item(key)? {
                    file_changes.set_item(key, value)?;
                }
            }
        }
        Ok(Some(file_changes))
    }

    type BatchKey = (String, String, String, Option<i64>);

    const BATCH_FIELDS: [&str; 4] = [
        "_batchTotal",
        "_batchDone",
        "_batchFailed",
        "_batchFailedOrdinals",
    ];
    const BATCH_TERMINAL: [&str; 10] = [
        "done",
        "completed",
        "error",
        "failed",
        "rejected",
        "cancelled",
        "canceled",
        "aborted",
        "interrupted",
        "unanswerable",
    ];

    fn or_text(value: Option<Bound<'_, PyAny>>) -> PyResult<String> {
        match value {
            Some(value) if value.is_truthy()? => Ok(value.extract::<String>()?),
            _ => Ok(String::new()),
        }
    }

    fn or_text2(
        first: Option<Bound<'_, PyAny>>,
        second: Option<Bound<'_, PyAny>>,
    ) -> PyResult<String> {
        if let Some(value) = first {
            if value.is_truthy()? {
                return value.extract::<String>();
            }
        }
        or_text(second)
    }

    fn optional_text(value: Option<Bound<'_, PyAny>>) -> PyResult<Option<String>> {
        match value {
            Some(value) if value.is_truthy()? => Ok(value.extract::<String>().ok()),
            _ => Ok(Some(String::new())),
        }
    }

    fn optional_text2(
        first: Option<Bound<'_, PyAny>>,
        second: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Option<String>> {
        if let Some(value) = first {
            if value.is_truthy()? {
                return Ok(value.extract::<String>().ok());
            }
        }
        optional_text(second)
    }

    fn round_number(value: Option<Bound<'_, PyAny>>) -> PyResult<Option<i64>> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() {
            return Ok(Some(value.extract::<i64>()?));
        }
        Ok(None)
    }

    #[pyfunction]
    pub fn batch_round_key(row: &Bound<'_, PyAny>) -> PyResult<Option<BatchKey>> {
        let Ok(row) = row.cast::<PyDict>() else {
            return Ok(None);
        };
        let Some(attempt) =
            optional_text2(row.get_item("attemptId")?, row.get_item("_attemptId")?)?
        else {
            return Ok(None);
        };
        let Some(task_id) = optional_text2(row.get_item("taskId")?, row.get_item("_taskId")?)?
        else {
            return Ok(None);
        };
        let Some(call) = optional_text(row.get_item("toolCallId")?)? else {
            return Ok(None);
        };
        let number = round_number(row.get_item("roundNum")?)?;
        if call.is_empty() && number.is_none() {
            return Ok(None);
        }
        Ok(Some((attempt, task_id, call, number)))
    }

    fn terminal_status(row: &Bound<'_, PyAny>) -> PyResult<bool> {
        let Some(value) = get_or_none(row, "status")? else {
            return Ok(false);
        };
        let Ok(status) = value.extract::<String>() else {
            return Ok(false);
        };
        Ok(BATCH_TERMINAL.contains(&status.as_str()))
    }

    #[pyfunction]
    pub fn batch_progress_target(
        rows: &Bound<'_, PyAny>,
        task: &Bound<'_, PyAny>,
        event: &Bound<'_, PyAny>,
    ) -> PyResult<Option<usize>> {
        let attempt = or_text2(
            get_or_none(task, "_attemptId")?,
            get_or_none(task, "attemptId")?,
        )?;
        let task_id = or_text2(get_or_none(task, "id")?, get_or_none(task, "taskId")?)?;
        if let Some(value) = get_or_none(event, "attemptId")? {
            if value.is_truthy()? && value.extract::<String>()? != attempt {
                return Ok(None);
            }
        }
        if let Some(value) = get_or_none(event, "taskId")? {
            if value.is_truthy()? && value.extract::<String>()? != task_id {
                return Ok(None);
            }
        }
        let call = or_text(get_or_none(event, "toolCallId")?)?;
        let number = round_number(get_or_none(event, "roundNum")?)?;
        if call.is_empty() && number.is_none() {
            return Ok(None);
        }
        let mut matches = Vec::new();
        for (index, row) in rows.try_iter()?.enumerate() {
            let Ok(row) = row?.cast::<PyDict>().cloned() else {
                continue;
            };
            let row_attempt = or_text2(row.get_item("attemptId")?, row.get_item("_attemptId")?)?;
            let row_task = or_text2(row.get_item("taskId")?, row.get_item("_taskId")?)?;
            if row_attempt != attempt || row_task != task_id {
                continue;
            }
            if !call.is_empty() && or_text(row.get_item("toolCallId")?)? != call {
                continue;
            }
            if let Some(number) = number {
                if round_number(row.get_item("roundNum")?)? != Some(number) {
                    continue;
                }
            }
            matches.push(index);
        }
        Ok(if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        })
    }

    fn dict_has_fields(row: &Bound<'_, PyAny>, fields: &[&str]) -> PyResult<bool> {
        let row = row.cast::<PyDict>()?;
        for field in fields {
            if row.contains(field)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn replace_with_copy(
        result: &Bound<'_, PyList>,
        index: usize,
        source: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        if source.cast::<PyDict>().is_ok() {
            result.set_item(index, copy_dict(source)?)?;
        } else {
            result.set_item(index, source)?;
        }
        Ok(())
    }

    #[pyfunction]
    pub fn merge_batch_progress<'py>(
        py: Python<'py>,
        rows: &Bound<'py, PyAny>,
        previous_rows: &Bound<'py, PyAny>,
        task: &Bound<'py, PyAny>,
        event: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let mut old: std::collections::HashMap<BatchKey, Vec<Bound<'py, PyAny>>> =
            std::collections::HashMap::new();
        if let Ok(previous_rows) = previous_rows.cast::<PyList>() {
            for row in previous_rows.iter() {
                if let Some(key) = batch_round_key(&row)? {
                    old.entry(key).or_default().push(row);
                }
            }
        }
        let mut current: std::collections::HashMap<BatchKey, Vec<usize>> =
            std::collections::HashMap::new();
        let source_rows = rows.cast::<PyList>()?;
        for (index, row) in source_rows.iter().enumerate() {
            if let Some(key) = batch_round_key(&row)? {
                current.entry(key).or_default().push(index);
            }
        }
        let result = PyList::empty(py);
        for row in source_rows.iter() {
            result.append(row)?;
        }
        let terminal_event = match get_or_none(event, "type")? {
            Some(value) => matches!(
                value.extract::<String>().ok().as_deref(),
                Some("done" | "error" | "aborted")
            ),
            None => false,
        };
        for (key, positions) in current {
            let Some(previous) = old.get(&key) else {
                continue;
            };
            if positions.len() != 1 || previous.len() != 1 {
                continue;
            }
            let index = positions[0];
            let previous = &previous[0];
            if !dict_has_fields(previous, &BATCH_FIELDS)? {
                if is_batch_item_progress(event)?
                    && terminal_status(previous)?
                    && !terminal_status(&result.get_item(index)?)?
                {
                    replace_with_copy(&result, index, previous)?;
                }
                continue;
            }
            let mut row = copy_dict(&result.get_item(index)?)?;
            if terminal_status(previous)? && !terminal_status(&row)? {
                row = copy_dict(previous)?;
            }
            let previous_dict = previous.cast::<PyDict>()?;
            for field in BATCH_FIELDS {
                if let Some(value) = previous_dict.get_item(field)? {
                    row.set_item(field, value)?;
                }
            }
            if terminal_event || terminal_status(row.as_any())? {
                row.del_item("_batchFailedOrdinals").ok();
            }
            result.set_item(index, row)?;
        }
        if !is_batch_item_progress(event)? {
            return Ok(result);
        }
        if get_or_none(task, "aborted")?.is_some_and(|value| value.is_truthy().unwrap_or(false)) {
            return Ok(result);
        }
        let total = match get_or_none(event, "batchTotal")? {
            Some(value) if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() => {
                value.extract::<i64>()?
            }
            _ => return Ok(result),
        };
        let ordinal = match get_or_none(event, "batchDone")? {
            Some(value) if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() => {
                value.extract::<i64>()?
            }
            _ => return Ok(result),
        };
        if total < 1 || ordinal < 1 || ordinal > total {
            return Ok(result);
        }
        let Some(index) = batch_progress_target(&result, task, event)? else {
            return Ok(result);
        };
        let row = copy_dict(&result.get_item(index)?)?;
        if terminal_status(&row)? {
            return Ok(result);
        }
        if let Some(existing) = get_or_none(&row, "_batchTotal")? {
            if existing.extract::<i64>().ok() != Some(total) {
                return Ok(result);
            }
        }
        row.set_item("_batchTotal", total)?;
        let done = get_or_none(&row, "_batchDone")?
            .and_then(|value| value.extract::<i64>().ok())
            .unwrap_or(0);
        row.set_item("_batchDone", done.max(ordinal))?;
        let batch_ok_false = match get_or_none(event, "batchOk")? {
            Some(value) => value.is_instance_of::<PyBool>() && !value.is_truthy()?,
            None => false,
        };
        if batch_ok_false {
            let mut ordinals: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
            if let Some(failed) = get_or_none(&row, "_batchFailedOrdinals")? {
                let values = if let Ok(text) = failed.extract::<String>() {
                    serde_json::from_str::<serde_json::Value>(&text).ok()
                } else {
                    None
                };
                let values = values.or_else(|| {
                    failed.cast::<PyList>().ok().map(|list| {
                        serde_json::Value::Array(
                            list.iter()
                                .filter_map(|item| item.extract::<i64>().ok())
                                .map(serde_json::Value::from)
                                .collect(),
                        )
                    })
                });
                if let Some(serde_json::Value::Array(values)) = values {
                    for value in values {
                        if let Some(value) = value.as_i64() {
                            if 1 <= value && value <= total {
                                ordinals.insert(value);
                            }
                        }
                    }
                }
            }
            ordinals.insert(ordinal);
            let encoded = serde_json::to_string(&ordinals.iter().collect::<Vec<_>>())
                .unwrap_or_else(|_| "[]".to_owned());
            row.set_item("_batchFailedOrdinals", encoded)?;
            let prior = get_or_none(&row, "_batchFailed")?
                .and_then(|value| value.extract::<i64>().ok())
                .unwrap_or(0);
            row.set_item("_batchFailed", prior.max(ordinals.len() as i64))?;
        }
        result.set_item(index, row)?;
        Ok(result)
    }

    const TRANSIENT_OUTPUT_FIELDS: [&str; 3] = [
        "_partialOutput",
        "_partialOutputTotalChars",
        "_partialOutputTruncated",
    ];

    #[pyfunction]
    pub fn trim_tool_round_copy<'py>(row: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let Ok(dict) = row.cast::<PyDict>() else {
            return Ok(row.clone());
        };
        let closed = dict.contains("_toolResultPublicationClosed")?;
        let done = dict
            .get_item("status")?
            .and_then(|value| value.extract::<String>().ok())
            .as_deref()
            == Some("done");
        let transient = done
            && TRANSIENT_OUTPUT_FIELDS
                .iter()
                .any(|field| dict.contains(field).unwrap_or(false));
        if !closed && !transient {
            return Ok(row.clone());
        }
        let copy = copy_dict(row)?;
        copy.del_item("_toolResultPublicationClosed").ok();
        if done {
            for field in TRANSIENT_OUTPUT_FIELDS {
                copy.del_item(field).ok();
            }
        }
        Ok(copy.into_any())
    }

    #[pyfunction]
    pub fn trimmed_tool_rounds<'py>(
        py: Python<'py>,
        rows: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let out = PyList::empty(py);
        for row in rows.try_iter()? {
            out.append(trim_tool_round_copy(&row?)?)?;
        }
        Ok(out)
    }

    #[pyfunction]
    pub fn segments_without_round_mirror<'py>(
        py: Python<'py>,
        segments: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let out = PyList::empty(py);
        for segment in segments.try_iter()? {
            let segment = segment?;
            let Ok(dict) = segment.cast::<PyDict>() else {
                out.append(segment)?;
                continue;
            };
            if !dict.contains("_round")? {
                out.append(segment)?;
                continue;
            }
            let copy = dict_without(py, dict, "_round")?;
            out.append(copy)?;
        }
        Ok(out)
    }

    #[pyfunction]
    pub fn same_rows<'py>(rows: &Bound<'py, PyAny>) -> Bound<'py, PyAny> {
        rows.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn derive_one<'py>(
        py: Python<'py>,
        values: &Bound<'py, PyDict>,
        memos: &Bound<'py, PyDict>,
        next_memos: &Bound<'py, PyDict>,
        plans: &Bound<'py, PyDict>,
        field: &str,
        derive: &Bound<'py, PyAny>,
        weigh: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>> {
        let Some(rows) = values.get_item(field)? else {
            return Ok(None);
        };
        if rows.cast::<PyList>().is_err() {
            return Ok(None);
        }
        let previous = memos
            .get_item(field)?
            .unwrap_or_else(|| py.None().into_bound(py));
        let settled = py.import("lib.conversation_sync.settled_rows")?;
        let kwargs = PyDict::new(py);
        if let Some(weigh) = weigh {
            kwargs.set_item("weigh", weigh)?;
        }
        let result = settled
            .getattr("derive_rows")?
            .call((rows.clone(), derive, previous), Some(&kwargs))?;
        let result = result.cast::<PyTuple>()?;
        let derived = result.get_item(0)?;
        let memo = result.get_item(1)?;
        values.set_item(field, &derived)?;
        next_memos.set_item(field, &memo)?;
        let identity: i64 = py
            .import("builtins")?
            .getattr("id")?
            .call1((&derived,))?
            .extract()?;
        plans.set_item(identity, &memo)?;
        Ok(Some((derived, memo)))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn derive_history_rows<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        values: &Bound<'py, PyAny>,
        api_derive: &Bound<'py, PyAny>,
        tool_derive: &Bound<'py, PyAny>,
        segment_derive: &Bound<'py, PyAny>,
        same_derive: &Bound<'py, PyAny>,
        tool_weigh: &Bound<'py, PyAny>,
        compact: &Bound<'py, PyAny>,
        injected_notes_field: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let task = task.cast::<PyDict>()?;
        let values = values.cast::<PyDict>()?;
        let memos = match task.get_item("_projectionCaptureRows")? {
            Some(value) if value.cast::<PyDict>().is_ok() => value.cast::<PyDict>()?.clone(),
            _ => PyDict::new(py),
        };
        let next_memos = PyDict::new(py);
        let plans = PyDict::new(py);

        if let Some(api_rounds) = values.get_item("apiRounds")? {
            if api_rounds.is_instance_of::<PyList>() && api_rounds.is_truthy()? {
                derive_one(
                    py,
                    values,
                    &memos,
                    &next_memos,
                    &plans,
                    "apiRounds",
                    api_derive,
                    None,
                )?;
            }
        }
        if let Some(tool_rounds) = values.get_item("toolRounds")? {
            if tool_rounds.is_instance_of::<PyList>() {
                if let Some((rows, memo)) = derive_one(
                    py,
                    values,
                    &memos,
                    &next_memos,
                    &plans,
                    "toolRounds",
                    tool_derive,
                    Some(tool_weigh),
                )? {
                    let live = memo.getattr("live")?;
                    let mut summed = 0i64.into_pyobject(py)?.into_any();
                    for position in live.try_iter()? {
                        let position: usize = position?.extract()?;
                        let row = rows.cast::<PyList>()?.get_item(position)?;
                        let value = tool_weigh.call1((row,))?;
                        summed = summed.call_method1("__add__", (value,))?;
                    }
                    let weight = memo.getattr("weight")?;
                    let payload_chars = weight.call_method1("__add__", (summed,))?;
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("payload_chars", payload_chars)?;
                    let compacted = compact.call((rows.clone(),), Some(&kwargs))?;
                    if !compacted.is(&rows) {
                        let identity: i64 = py
                            .import("builtins")?
                            .getattr("id")?
                            .call1((&rows,))?
                            .extract()?;
                        plans.del_item(identity).ok();
                        values.set_item("toolRounds", compacted)?;
                    }
                }
            }
        }
        if let Some(segments) = values.get_item("segments")? {
            if segments.is_instance_of::<PyList>() {
                derive_one(
                    py,
                    values,
                    &memos,
                    &next_memos,
                    &plans,
                    "segments",
                    segment_derive,
                    None,
                )?;
            }
        }
        for field in [
            "_timingStatusHistory",
            "_checkpointToolRounds",
            injected_notes_field,
        ] {
            if let Some(rows) = values.get_item(field)? {
                if rows.is_instance_of::<PyList>() && rows.is_truthy()? {
                    derive_one(
                        py,
                        values,
                        &memos,
                        &next_memos,
                        &plans,
                        field,
                        same_derive,
                        None,
                    )?;
                }
            }
        }
        task.set_item("_projectionCaptureRows", next_memos)?;
        Ok(plans)
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn task_projection_base<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
        raw_event: Option<&Bound<'py, PyAny>>,
        owns_visible_run_turns: bool,
        merged_rounds: &Bound<'py, PyAny>,
        fields: &Bound<'py, PyAny>,
        trim: &Bound<'py, PyAny>,
        compact: &Bound<'py, PyAny>,
        todo_state: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let projection = copy_dict(previous)?;
        let content = if owns_visible_run_turns {
            get_or_none(previous, "content")?.unwrap_or_else(|| PyString::new(py, "").into_any())
        } else {
            match get_or_none(task, "content")? {
                Some(value) if value.is_truthy()? => value,
                _ => PyString::new(py, "").into_any(),
            }
        };
        let thinking = if owns_visible_run_turns {
            get_or_none(previous, "thinking")?.unwrap_or_else(|| PyString::new(py, "").into_any())
        } else {
            match get_or_none(task, "thinking")? {
                Some(value) if !value.is_none() => value,
                _ => get_or_none(previous, "thinking")?
                    .unwrap_or_else(|| PyString::new(py, "").into_any()),
            }
        };
        let projected = PyList::empty(py);
        for row in merged_rounds.try_iter()? {
            projected.append(trim.call1((row?,))?)?;
        }
        let previous_batch = get_or_none(previous, "toolRounds")?;
        let batch_event = match raw_event {
            Some(event) => is_batch_item_progress(event)?,
            None => false,
        };
        let mut previous_batch_value = previous_batch.clone();
        if batch_event
            && raw_event
                .and_then(|event| get_or_none(event, "status").ok().flatten())
                .is_some_and(|value| value.is_truthy().unwrap_or(false))
            && previous_batch
                .as_ref()
                .is_some_and(|value| value.is_instance_of::<PyList>())
        {
            let previous_rows = previous_batch.as_ref().unwrap();
            previous_batch_value = Some(
                merge_batch_progress(py, previous_rows, previous_rows, task, raw_event.unwrap())?
                    .into_any(),
            );
        }
        let empty_event;
        let event = match raw_event {
            Some(event) => event,
            None => {
                empty_event = PyDict::new(py).into_any();
                &empty_event
            }
        };
        let previous_rows = previous_batch_value.as_ref().unwrap_or(event);
        let merged = merge_batch_progress(py, &projected, previous_rows, task, event)?;
        let compacted = compact.call1((merged,))?;
        projection.set_item("content", content)?;
        projection.set_item("thinking", thinking)?;
        projection.set_item("toolRounds", compacted)?;
        if let Some(images) = get_or_none(task, "_mcpImages")? {
            if !images.is_none() {
                let list = PyList::empty(py);
                if let Some(values) = get_or_none(task, "_mcpImages")? {
                    if !values.is_none() {
                        for value in values.try_iter()? {
                            list.append(value?)?;
                        }
                    }
                }
                projection.set_item("images", list)?;
            }
        }
        let skip = [
            "segments",
            "modifiedFiles",
            "modifiedFileList",
            "modifiedFilesTruncated",
            "todoState",
        ];
        for pair in fields.try_iter()? {
            let pair = pair?;
            let source: String = pair.get_item(0)?.extract()?;
            let target = pair.get_item(1)?;
            if owns_visible_run_turns && skip.contains(&source.as_str()) {
                continue;
            }
            if let Some(value) = get_or_none(task, &source)? {
                if !value.is_none() {
                    projection.set_item(target, value)?;
                }
            }
        }
        if !owns_visible_run_turns {
            if let Some(todo) = get_or_none(task, "_todoState")? {
                if todo.is_truthy()? {
                    projection.set_item("todoState", todo_state.call1((todo,))?)?;
                }
            }
        }
        Ok(projection)
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn task_projection_tail<'py>(
        py: Python<'py>,
        projection: &Bound<'py, PyDict>,
        task: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
        raw_event: Option<&Bound<'py, PyAny>>,
        lanes: &Bound<'py, PyAny>,
        attempt_id: &str,
        background_record: &Bound<'py, PyAny>,
        sanitize_rounds: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        for lane in lanes.try_iter()? {
            let lane = lane?;
            let source: String = lane.get_item(0)?.extract()?;
            let target: String = lane.get_item(1)?.extract()?;
            let channel: String = lane.get_item(2)?.extract()?;
            let mut records = match get_or_none(task, &source)? {
                Some(value) if !value.is_none() => Some(value),
                _ => projection.get_item(&target)?,
            };
            let background_event = raw_event
                .and_then(|event| get_or_none(event, "type").ok().flatten())
                .is_some_and(|value| {
                    value.extract::<String>().ok().as_deref() == Some("background_command_inject")
                });
            let previous_records = get_or_none(previous, &target)?;
            if source == "_bgCommandInjects"
                && (records.is_some() || previous_records.is_some() || background_event)
            {
                let empty = PyDict::new(py).into_any();
                let previous_records = previous_records.as_ref().unwrap_or(&empty);
                let committed = projection_injection_records(py, previous_records, &channel)?;
                let local = match records.as_ref() {
                    Some(records) => projection_injection_records(py, records, &channel)?,
                    None => PyList::empty(py).into_any(),
                };
                let merged = PyList::empty(py);
                let mut known = std::collections::HashSet::new();
                if let Ok(committed) = committed.cast::<PyList>() {
                    for item in committed.iter() {
                        if let Ok(item_dict) = item.cast::<PyDict>() {
                            if let Some(block) = item_dict.get_item("blockId")? {
                                if let Ok(text) = block.extract::<String>() {
                                    known.insert(text);
                                }
                            }
                        }
                        merged.append(item)?;
                    }
                }
                if let Ok(local) = local.cast::<PyList>() {
                    for item in local.iter() {
                        let block = item.cast::<PyDict>().ok().and_then(|dict| {
                            dict.get_item("blockId")
                                .ok()
                                .flatten()
                                .and_then(|value| value.extract::<String>().ok())
                        });
                        if block.as_ref().is_none_or(|block| !known.contains(block)) {
                            merged.append(item)?;
                        }
                    }
                }
                if background_event {
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("attempt_id", attempt_id)?;
                    let receipt = background_record.call((raw_event.unwrap(),), Some(&kwargs))?;
                    let receipt_id = receipt
                        .cast::<PyDict>()?
                        .get_item("blockId")?
                        .and_then(|value| value.extract::<String>().ok());
                    let filtered = PyList::empty(py);
                    for item in merged.iter() {
                        let block = item.cast::<PyDict>().ok().and_then(|dict| {
                            dict.get_item("blockId")
                                .ok()
                                .flatten()
                                .and_then(|value| value.extract::<String>().ok())
                        });
                        if block != receipt_id {
                            filtered.append(item)?;
                        }
                    }
                    filtered.append(receipt)?;
                    records = Some(filtered.into_any());
                } else {
                    records = Some(merged.into_any());
                }
            }
            if source == "_userSteerInjects" && records.is_some() {
                let previous_value =
                    get_or_none(previous, &target)?.unwrap_or_else(|| py.None().into_bound(py));
                records = Some(merge_user_steer_records(
                    py,
                    &previous_value,
                    records.as_ref().unwrap(),
                )?);
            }
            if let Some(records) = records {
                projection.set_item(
                    &target,
                    projection_injection_records(py, &records, &channel)?,
                )?;
            }
        }
        let previous_provenance = projection
            .get_item("provenance")?
            .unwrap_or_else(|| py.None().into_bound(py));
        let provenance = projection_provenance(py, task, &previous_provenance)?;
        if !provenance.is_none() {
            projection.set_item("provenance", provenance)?;
        }
        let task_id = get_or_none(task, "id")?
            .and_then(|value| value.extract::<String>().ok())
            .or_else(|| {
                get_or_none(task, "taskId")
                    .ok()
                    .flatten()
                    .and_then(|value| value.extract::<String>().ok())
            })
            .unwrap_or_default();
        let file_changes = file_changes_block(py, &task_id, projection)?;
        if let Some(file_changes) = file_changes {
            projection.set_item("fileChanges", file_changes)?;
        }
        if let Some(rounds) = get_or_none(task, "apiRounds")? {
            if rounds.is_truthy()? {
                projection.set_item("apiRounds", sanitize_rounds.call1((rounds,))?)?;
            }
        }
        Ok(projection.clone())
    }

    #[pyfunction]
    pub fn carried_evidence_reference<'py>(
        py: Python<'py>,
        event_kind: &str,
        task_event: Option<&Bound<'py, PyAny>>,
        structural_types: Vec<String>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(task_event) = task_event else {
            return Ok(None);
        };
        if !structural_types.iter().any(|value| value == event_kind) {
            return Ok(None);
        }
        let Ok(task_event) = task_event.cast::<PyDict>() else {
            return Ok(None);
        };
        let task_id = task_event
            .get_item("task_id")?
            .and_then(|value| value.extract::<String>().ok());
        let sequence = task_event.get_item("sequence")?.and_then(|value| {
            if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() {
                value.extract::<i64>().ok()
            } else {
                None
            }
        });
        let Some(task_id) = task_id.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let Some(sequence) = sequence.filter(|value| *value >= 0) else {
            return Ok(None);
        };
        if task_event
            .get_item("event")?
            .is_none_or(|value| value.cast::<PyDict>().is_err())
        {
            return Ok(None);
        }
        let reference = PyDict::new(py);
        reference.set_item("taskId", task_id)?;
        reference.set_item("sequence", sequence)?;
        Ok(Some(reference))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn projection_update_event_payload<'py>(
        py: Python<'py>,
        phase: &Bound<'py, PyAny>,
        event_kind: &str,
        raw_event: &Bound<'py, PyAny>,
        task_event: Option<&Bound<'py, PyAny>>,
        debug_events: Vec<String>,
        structural_types: Vec<String>,
        reference_key: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let payload = PyDict::new(py);
        payload.set_item("phase", phase)?;
        payload.set_item("updateKind", event_kind)?;
        if debug_events.iter().any(|value| value == event_kind) {
            let reference =
                carried_evidence_reference(py, event_kind, task_event, structural_types)?;
            match reference {
                Some(reference) => payload.set_item(reference_key, reference)?,
                None => payload.set_item("event", raw_event)?,
            }
        }
        Ok(payload)
    }

    #[pyfunction]
    pub fn frame_projection_patch<'py>(
        py: Python<'py>,
        previous: &Bound<'py, PyAny>,
        projection: &Bound<'py, PyAny>,
        slim: bool,
        base_revision: i64,
        build_patch: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let source = PyDict::new(py);
        if slim {
            let previous = previous.cast::<PyDict>()?;
            for field in ["content", "thinking"] {
                if let Some(value) = previous.get_item(field)? {
                    source.set_item(field, value)?;
                }
            }
        }
        let kwargs = PyDict::new(py);
        kwargs.set_item("base_revision", base_revision)?;
        kwargs.set_item("target_revision", base_revision + 1)?;
        let patch = if slim {
            build_patch.call((source.into_any(), projection), Some(&kwargs))?
        } else {
            build_patch.call((previous, projection), Some(&kwargs))?
        };
        let payload = PyDict::new(py);
        payload.set_item("projection_patch", patch)?;
        if !slim {
            payload.set_item("projection_segments_stable", true)?;
        }
        Ok(payload)
    }

    #[pyfunction]
    pub fn task_projection_state<'py>(
        task: &Bound<'py, PyAny>,
        attempt_id: &str,
        user_id: i64,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(state) = get_or_none(task, "_turnProjectionState")? else {
            return Ok(None);
        };
        let Ok(state) = state.cast::<PyDict>() else {
            return Ok(None);
        };
        let revision = match state.get_item("projectionRevision")? {
            Some(value) if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() => {
                value.extract::<i64>()?
            }
            _ => return Ok(None),
        };
        let Some(projection) = state.get_item("projection")? else {
            return Ok(None);
        };
        if projection.cast::<PyDict>().is_err()
            || state
                .get_item("attemptId")?
                .and_then(|v| v.extract::<String>().ok())
                .as_deref()
                != Some(attempt_id)
            || state
                .get_item("userId")?
                .and_then(|v| v.extract::<i64>().ok())
                != Some(user_id)
            || revision < 0
        {
            return Ok(None);
        }
        match state.get_item("segmentsStable")? {
            None => {}
            Some(value) if value.is_instance_of::<PyBool>() => {}
            _ => return Ok(None),
        }
        let task_turn_id = get_or_none(task, "_turnId")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        if !task_turn_id.is_empty()
            && state
                .get_item("turnId")?
                .and_then(|v| v.extract::<String>().ok())
                != Some(task_turn_id)
        {
            return Ok(None);
        }
        Ok(Some(state.clone().into_any()))
    }

    #[pyfunction]
    pub fn executor_written_steers<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
    ) -> PyResult<Option<(i64, Bound<'py, PyList>)>> {
        let Some(state) = get_or_none(task, "_turnProjectionState")? else {
            return Ok(None);
        };
        let Ok(state) = state.cast::<PyDict>() else {
            return Ok(None);
        };
        let attempt = get_or_none(task, "_attemptId")?;
        let state_attempt = state.get_item("attemptId")?;
        let same = match (attempt.as_ref(), state_attempt.as_ref()) {
            (Some(left), Some(right)) => left.eq(right)?,
            (None, None) => true,
            _ => false,
        };
        if !same {
            return Ok(None);
        }
        let revision = match state.get_item("projectionRevision")? {
            Some(value) if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() => {
                value.extract::<i64>()?
            }
            _ => return Ok(None),
        };
        let Some(projection) = state.get_item("projection")? else {
            return Ok(None);
        };
        if projection.cast::<PyDict>().is_err() {
            return Ok(None);
        }
        let records = PyList::empty(py);
        if let Some(value) = get_or_none(&projection, "_userSteerInjects")? {
            if let Ok(list) = value.cast::<PyList>() {
                for item in list.iter() {
                    records.append(item)?;
                }
            }
        }
        Ok(Some((revision, records)))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn remember_task_projection_state<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyDict>,
        attempt_id: &str,
        user_id: i64,
        turn: &Bound<'py, PyAny>,
        projection: &Bound<'py, PyDict>,
        projection_revision: i64,
        segments_stable: bool,
    ) -> PyResult<()> {
        let conversation = get_or_none(turn, "conversationId")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .or_else(|| {
                get_or_none(task, "convId")
                    .ok()
                    .flatten()
                    .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
                    .transpose()
                    .ok()
                    .flatten()
            })
            .unwrap_or_default();
        let turn_id = get_or_none(turn, "turnId")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .or_else(|| {
                get_or_none(task, "_turnId")
                    .ok()
                    .flatten()
                    .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
                    .transpose()
                    .ok()
                    .flatten()
            })
            .unwrap_or_default();
        let actor = get_or_none(turn, "actor")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .or_else(|| {
                get_or_none(task, "_turnActor")
                    .ok()
                    .flatten()
                    .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
                    .transpose()
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| "assistant".to_owned());
        let state = PyDict::new(py);
        state.set_item("attemptId", attempt_id)?;
        state.set_item("userId", user_id)?;
        state.set_item("conversationId", conversation)?;
        state.set_item("turnId", turn_id)?;
        state.set_item("actor", actor)?;
        state.set_item("projectionRevision", projection_revision)?;
        state.set_item("projection", projection)?;
        state.set_item("segmentsStable", segments_stable)?;
        task.set_item("_turnProjectionState", state)?;
        Ok(())
    }

    #[pyfunction]
    pub fn is_frame_overflow_error(code: &str, message: &str) -> bool {
        code == "storage_payload_too_large"
            || (code == "database_protocol_error"
                && message.to_lowercase().contains(FRAME_LIMIT_FRAGMENT))
    }

    #[pyfunction]
    pub fn is_settleable_budget_refusal(code: &str, message: &str) -> bool {
        code == "database_resource_exhausted" && message == SETTLEABLE_BUDGET_REFUSAL
    }

    #[pyfunction]
    pub fn refused_frame_is_loggable(
        code: &str,
        message: &str,
        has_task_event: bool,
        barrier: bool,
    ) -> bool {
        is_settleable_budget_refusal(code, message) && has_task_event && !barrier
    }

    #[pyfunction]
    pub fn stamp_task_abort(task: &Bound<'_, PyDict>, reason: &str) -> PyResult<bool> {
        if get_or_none(task.as_any(), "aborted")?
            .is_some_and(|value| value.is_truthy().unwrap_or(false))
        {
            return Ok(false);
        }
        task.set_item("aborted", true)?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs_f64())
            .unwrap_or_default();
        task.set_item("_abort_timestamp", timestamp)?;
        task.set_item("_abort_reason", reason)?;
        Ok(true)
    }

    fn frame_rows<'py>(
        py: Python<'py>,
        previous: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match get_or_none(previous, "toolRounds")? {
            Some(value) if value.is_truthy()? => Ok(value),
            _ => Ok(PyList::empty(py).into_any()),
        }
    }

    fn stable_frame<'py>(
        callback: &Bound<'py, PyAny>,
        projection: &Bound<'py, PyAny>,
        actor: &str,
        status: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let kwargs = PyDict::new(projection.py());
        kwargs.set_item("actor", actor)?;
        kwargs.set_item("status", status)?;
        callback.call((projection,), Some(&kwargs))
    }

    fn delta_pair<'py>(
        callback: &Bound<'py, PyAny>,
        source: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let result = callback.call1((source, previous))?;
        let pair = result.cast::<PyTuple>()?;
        Ok((pair.get_item(0)?, pair.get_item(1)?))
    }

    fn membership(container: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        container
            .call_method1("__contains__", (value,))?
            .is_truthy()
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn frame_projection<'py>(
        py: Python<'py>,
        source: &Bound<'py, PyAny>,
        previous: &Bound<'py, PyAny>,
        raw_event: &Bound<'py, PyAny>,
        mut slim: bool,
        oversize_circuit_open: bool,
        segments_stable: bool,
        actor: &str,
        is_batch_item_progress: &Bound<'py, PyAny>,
        batch_progress_target: &Bound<'py, PyAny>,
        merge_batch_progress: &Bound<'py, PyAny>,
        delta_text_fields: &Bound<'py, PyAny>,
        projection_with_stable_segments: &Bound<'py, PyAny>,
        task_projection: &Bound<'py, PyAny>,
        terminal_statuses: &Bound<'py, PyAny>,
    ) -> PyResult<(bool, Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let mut previous = previous.clone();
        let batch_item = is_batch_item_progress.call1((raw_event,))?.is_truthy()?;
        if batch_item {
            let aborted = get_or_none(source, "aborted")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if aborted {
                if !segments_stable {
                    previous =
                        stable_frame(projection_with_stable_segments, &previous, actor, "running")?;
                }
                return Ok((false, previous.clone(), previous));
            }
            let rows = frame_rows(py, &previous)?;
            let target = batch_progress_target.call1((rows.clone(), source, raw_event))?;
            if !target.is_none() {
                let index: usize = target.extract()?;
                let row = rows.get_item(index)?;
                let status = get_or_none(&row, "status")?;
                let terminal = match status {
                    Some(status) => membership(terminal_statuses, &status)?,
                    None => false,
                };
                if terminal {
                    if !segments_stable {
                        previous = stable_frame(
                            projection_with_stable_segments,
                            &previous,
                            actor,
                            "running",
                        )?;
                    }
                    return Ok((false, previous.clone(), previous));
                }
            }
            let has_status = get_or_none(raw_event, "status")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if !has_status && !target.is_none() {
                if !segments_stable {
                    previous =
                        stable_frame(projection_with_stable_segments, &previous, actor, "running")?;
                }
                let rows = frame_rows(py, &previous)?;
                let merged =
                    merge_batch_progress.call1((rows.clone(), rows.clone(), source, raw_event))?;
                let projection = py
                    .import("builtins")?
                    .getattr("dict")?
                    .call1((&previous,))?
                    .cast_into::<PyDict>()?;
                projection.set_item("toolRounds", merged)?;
                let (content, thinking) = delta_pair(delta_text_fields, source, &previous)?;
                projection.set_item("content", content)?;
                projection.set_item("thinking", thinking)?;
                let projection = stable_frame(
                    projection_with_stable_segments,
                    projection.as_any(),
                    actor,
                    "running",
                )?;
                return Ok((false, previous, projection));
            }
            slim = false;
        }
        if slim && !oversize_circuit_open {
            let (content, thinking) = delta_pair(delta_text_fields, source, &previous)?;
            let previous_content = get_or_none(&previous, "content")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            let previous_thinking = get_or_none(&previous, "thinking")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if (content.is_truthy()? && !previous_content)
                || (thinking.is_truthy()? && !previous_thinking)
            {
                slim = false;
            }
        }
        if slim {
            let (content, thinking) = delta_pair(delta_text_fields, source, &previous)?;
            let projection = PyDict::new(py);
            projection.set_item("content", content)?;
            projection.set_item("thinking", thinking)?;
            return Ok((true, previous, projection.into_any()));
        }
        if !segments_stable {
            previous = stable_frame(projection_with_stable_segments, &previous, actor, "running")?;
        }
        let projection = task_projection.call1((source, &previous, raw_event))?;
        Ok((false, previous, projection))
    }

    fn python_str(value: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(value.str()?.to_string_lossy().into_owned())
    }

    fn copy_projection<'py>(
        py: Python<'py>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        py.import("builtins")?
            .getattr("dict")?
            .call1((value,))?
            .cast_into::<PyDict>()
            .map_err(PyErr::from)
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn prepare_task_event_batch_entry<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        raw_event: &Bound<'py, PyAny>,
        task_event: &Bound<'py, PyAny>,
        projection_source: &Bound<'py, PyAny>,
        attempt_id: &str,
        user_id: i64,
        actor: &str,
        previous: &Bound<'py, PyAny>,
        segments_stable: bool,
        revision: i64,
        fold_due: bool,
        live_flow: bool,
        now_ms: i64,
        oversize_circuit_open: bool,
        frame_projection: &Bound<'py, PyAny>,
        projection_update_event_payload: &Bound<'py, PyAny>,
        frame_projection_patch: &Bound<'py, PyAny>,
        task_event_projection_is_progress: &Bound<'py, PyAny>,
        publication_arguments: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyDict>, Bound<'py, PyAny>, bool, bool, usize)> {
        let source = if !live_flow && !projection_source.is_none() {
            projection_source.clone()
        } else {
            task.clone()
        };
        let source_is_task = source.is(task);
        if !source_is_task {
            let last_round = get_or_none(task, "_activityLastLlmRound")?
                .unwrap_or_else(|| 0i64.into_pyobject(py).unwrap().into_any());
            source
                .cast::<PyDict>()?
                .set_item("_activityLastLlmRound", last_round)?;
        }
        let event_kind = match get_or_none(raw_event, "type")? {
            Some(value) if value.is_truthy()? => python_str(&value)?,
            _ => "projection".to_owned(),
        };
        let progress = task_event_projection_is_progress
            .call1((raw_event,))?
            .is_truthy()?;
        let mut slim = oversize_circuit_open || (progress && !fold_due);
        let frame_kwargs = PyDict::new(py);
        frame_kwargs.set_item("slim", slim)?;
        frame_kwargs.set_item("oversize_circuit_open", oversize_circuit_open)?;
        frame_kwargs.set_item("segments_stable", segments_stable)?;
        frame_kwargs.set_item("actor", actor)?;
        let frame =
            frame_projection.call((source.clone(), previous, raw_event), Some(&frame_kwargs))?;
        let frame = frame.cast::<PyTuple>()?;
        slim = frame.get_item(0)?.extract()?;
        let baseline = frame.get_item(1)?;
        let projection = frame.get_item(2)?;
        if !source_is_task {
            if let Some(last_round) = get_or_none(&source, "_activityLastLlmRound")? {
                task.cast::<PyDict>()?
                    .set_item("_activityLastLlmRound", last_round)?;
            }
        }
        let phase = get_or_none(&source, "phase")?.unwrap_or_else(|| py.None().into_bound(py));
        let event_payload = projection_update_event_payload.call1((
            phase,
            event_kind.as_str(),
            raw_event,
            task_event,
        ))?;
        let task_id = match get_or_none(task, "id")? {
            Some(value) if value.is_truthy()? => python_str(&value)?,
            _ => String::new(),
        };
        let payload = PyDict::new(py);
        payload.set_item("attempt_id", attempt_id)?;
        payload.set_item("user_id", user_id)?;
        payload.set_item("task_id", task_id)?;
        payload.set_item("terminal", false)?;
        payload.set_item("status", "running")?;
        payload.set_item("settlement", PyDict::new(py))?;
        payload.set_item("error", PyDict::new(py))?;
        payload.set_item("event_type", "projection_updated")?;
        payload.set_item("event_payload", event_payload)?;
        payload.set_item("now", now_ms)?;
        let patch_kwargs = PyDict::new(py);
        patch_kwargs.set_item("slim", slim)?;
        patch_kwargs.set_item("base_revision", revision)?;
        let patch = frame_projection_patch
            .call((baseline.clone(), projection.clone()), Some(&patch_kwargs))?;
        let patch = patch.cast::<PyDict>()?;
        for (key, value) in patch.iter() {
            payload.set_item(key, value)?;
        }
        let publication = publication_arguments.call1((task,))?;
        let publication = publication.cast::<PyDict>()?;
        for (key, value) in publication.iter() {
            payload.set_item(key, value)?;
        }
        if let Some(flow_root) = get_or_none(task, "_flowRootAttemptId")? {
            if flow_root.is_truthy()? {
                payload.set_item("flow_root_attempt_id", flow_root)?;
            }
        }
        payload.set_item("task_event", task_event)?;
        let applied = if slim {
            let applied = copy_projection(py, &baseline)?;
            if let Some(content) = get_or_none(&projection, "content")? {
                applied.set_item("content", content)?;
            }
            if let Some(thinking) = get_or_none(&projection, "thinking")? {
                applied.set_item("thinking", thinking)?;
            }
            applied.into_any()
        } else {
            projection
        };
        let preceding = get_or_none(task_event, "preceding_events")?;
        let extra = match preceding {
            Some(value) if value.is_truthy()? => value.len()?,
            _ => 0,
        };
        Ok((payload, applied, slim, progress, 1 + extra))
    }

    fn exact_true(value: &Bound<'_, PyAny>) -> PyResult<bool> {
        Ok(value.is_instance_of::<PyBool>() && value.is_truthy()?)
    }

    fn is_mapping(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let mapping = py.import("collections.abc")?.getattr("Mapping")?;
        py.import("builtins")?
            .getattr("isinstance")?
            .call1((value, mapping))?
            .is_truthy()
    }

    fn prepared_field<'py>(
        prepared: &Bound<'py, PyAny>,
        field: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        prepared.getattr(field)
    }

    #[pyfunction]
    pub fn authority_lacks_turn_event_batch(code: &str, message: &str) -> bool {
        matches!(code, "unknown_operation" | "operation_not_implemented")
            || (code == "database_internal" && message == "unknown_operation")
            || (code == "database_protocol_error" && message == "Unknown storage operation")
    }

    #[pyfunction]
    pub fn unknown_batch_prefix_length(
        marker: &Bound<'_, PyAny>,
        attempt_id: &str,
        pending_sequences: &Bound<'_, PyAny>,
    ) -> PyResult<Option<usize>> {
        if marker.is_none() {
            return Ok(None);
        }
        let marker_attempt = get_or_none(marker, "attemptId")?;
        if marker_attempt
            .as_ref()
            .and_then(|value| value.extract::<String>().ok())
            .as_deref()
            != Some(attempt_id)
        {
            return Ok(None);
        }
        let Some(sequences) = get_or_none(marker, "sequences")? else {
            return Ok(None);
        };
        let Ok(sequences) = sequences.cast::<PyList>() else {
            return Ok(None);
        };
        let pending = pending_sequences.cast::<PyList>()?;
        if sequences.len() > pending.len() {
            return Ok(None);
        }
        for (marker_sequence, pending_sequence) in sequences.iter().zip(pending.iter()) {
            if !marker_sequence.eq(&pending_sequence)? {
                return Ok(None);
            }
        }
        Ok(Some(sequences.len()))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn plan_task_event_batch_chunk<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        entries: &Bound<'py, PyAny>,
        attempt_id: &str,
        user_id: i64,
        actor: &str,
        state: &Bound<'py, PyAny>,
        max_events: i64,
        max_bytes: i64,
        mut fold_due: bool,
        live_flow: bool,
        structural_followup_due: bool,
        prepare: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyList>, bool, bool)> {
        let revision = get_or_none(state, "projectionRevision")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("projectionRevision"))?
            .extract::<i64>()?;
        let mut previous = get_or_none(state, "projection")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("projection"))?;
        let mut segments_stable = true;
        if let Some(value) = get_or_none(state, "segmentsStable")? {
            if value.is_instance_of::<PyBool>() && !value.is_truthy()? {
                segments_stable = false;
            }
        }
        let chunk = PyList::empty(py);
        let mut rows: i64 = 0;
        let mut wire_bytes: i64 = 0;
        let mut progress = false;
        let mut structural = false;
        for entry in entries.try_iter()? {
            let entry = entry?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("attempt_id", attempt_id)?;
            kwargs.set_item("user_id", user_id)?;
            kwargs.set_item("actor", actor)?;
            kwargs.set_item("previous", &previous)?;
            kwargs.set_item("segments_stable", segments_stable)?;
            kwargs.set_item("revision", revision + chunk.len() as i64)?;
            kwargs.set_item("fold_due", fold_due)?;
            kwargs.set_item("live_flow", live_flow)?;
            let prepared = prepare.call((task, entry), Some(&kwargs))?;
            let entry_rows = prepared_field(&prepared, "rows")?.extract::<i64>()?;
            let entry_wire = prepared_field(&prepared, "wire_bytes")?.extract::<i64>()?;
            if !chunk.is_empty()
                && (rows + entry_rows > max_events || wire_bytes + entry_wire > max_bytes)
            {
                break;
            }
            let entry_progress = prepared_field(&prepared, "progress")?.is_truthy()?;
            let entry_slim = prepared_field(&prepared, "slim")?.is_truthy()?;
            chunk.append(&prepared)?;
            rows += entry_rows;
            wire_bytes += entry_wire;
            previous = prepared_field(&prepared, "applied_projection")?;
            segments_stable = !entry_slim;
            if !entry_slim {
                fold_due = structural_followup_due;
            }
            progress |= entry_progress;
            structural |= !entry_slim;
        }
        Ok((chunk, progress, structural))
    }

    #[pyfunction]
    pub fn classify_batch_error(
        code: &str,
        message: &str,
        request_not_dispatched: bool,
        chunk_len: usize,
        allow_rebase: bool,
    ) -> &'static str {
        let definitive = matches!(
            code,
            "turn_projection_stale"
                | "database_protocol_error"
                | "storage_payload_too_large"
                | "unknown_operation"
                | "operation_not_implemented"
                | "database_integrity"
                | "database_conflict"
                | "database_forbidden"
                | "database_invalid_payload"
                | "database_resource_exhausted"
        );
        if !definitive && !request_not_dispatched {
            return "unknown";
        }
        if code == "database_resource_exhausted" {
            return if chunk_len > 1 { "bisect" } else { "per_event" };
        }
        if authority_lacks_turn_event_batch(code, message) {
            return "per_event_unsupported";
        }
        if code == "turn_projection_stale" {
            return if allow_rebase {
                "stale"
            } else {
                "stale_rebase"
            };
        }
        if code == "database_integrity" {
            return "integrity";
        }
        if matches!(
            code,
            "database_protocol_error" | "storage_payload_too_large"
        ) {
            return "per_event_refused";
        }
        "raise"
    }

    #[pyfunction]
    pub fn validate_batch_result<'py>(
        py: Python<'py>,
        result: &Bound<'py, PyAny>,
        chunk_rows: &Bound<'py, PyAny>,
        revision: i64,
    ) -> PyResult<(&'static str, String)> {
        let Ok(items) = result.cast::<PyList>() else {
            return Ok((
                "error",
                "Storage did not confirm every batched turn event".to_owned(),
            ));
        };
        let Ok(rows) = chunk_rows.cast::<PyList>() else {
            return Ok((
                "error",
                "Storage did not confirm every batched turn event".to_owned(),
            ));
        };
        if items.len() != rows.len() {
            return Ok((
                "error",
                "Storage did not confirm every batched turn event".to_owned(),
            ));
        }
        for item in items.iter() {
            if !is_mapping(py, &item)? {
                return Ok((
                    "error",
                    "Storage did not confirm every batched turn event".to_owned(),
                ));
            }
        }
        let mut any_applied = false;
        for item in items.iter() {
            if get_or_none(&item, "applied")?
                .is_some_and(|value| value.is_truthy().unwrap_or(false))
            {
                any_applied = true;
                break;
            }
        }
        if !any_applied {
            return Ok(("rejected", String::new()));
        }
        for (offset, (item, expected_rows)) in items.iter().zip(rows.iter()).enumerate() {
            let applied = get_or_none(&item, "applied")?
                .is_some_and(|value| exact_true(&value).unwrap_or(false));
            let task_event_present =
                get_or_none(&item, "task_event")?.is_some_and(|value| !value.is_none());
            let revision_ok = get_or_none(&item, "projection_revision")?
                .is_some_and(|value| value.eq(revision + offset as i64 + 1).unwrap_or(false));
            let count = get_or_none(&item, "task_event_count")?;
            let count_ok = count.is_some_and(|value| {
                value.is_instance_of::<PyInt>()
                    && !value.is_instance_of::<PyBool>()
                    && value.eq(&expected_rows).unwrap_or(false)
            });
            if !applied || !task_event_present || !revision_ok || !count_ok {
                return Ok((
                    "error",
                    "Storage did not confirm the complete turn event batch".to_owned(),
                ));
            }
        }
        Ok(("valid", String::new()))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn unknown_batch_outcome<'py>(
        py: Python<'py>,
        attempt_id: &str,
        state: &Bound<'py, PyAny>,
        chunk: &Bound<'py, PyAny>,
        revision: i64,
        progress: bool,
        structural: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let chunk = chunk.cast::<PyList>()?;
        let sequences = PyList::empty(py);
        for prepared in chunk.iter() {
            sequences.append(prepared.getattr("entry")?.getattr("sequence")?)?;
        }
        let turn = PyDict::new(py);
        turn.set_item(
            "conversationId",
            get_or_none(state, "conversationId")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("conversationId"))?,
        )?;
        turn.set_item(
            "turnId",
            get_or_none(state, "turnId")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("turnId"))?,
        )?;
        turn.set_item(
            "actor",
            get_or_none(state, "actor")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("actor"))?,
        )?;
        let last = chunk
            .get_item(chunk.len().saturating_sub(1))?
            .getattr("applied_projection")?;
        let last_slim = chunk
            .get_item(chunk.len().saturating_sub(1))?
            .getattr("slim")?
            .is_truthy()?;
        let outcome = PyDict::new(py);
        outcome.set_item("attemptId", attempt_id)?;
        outcome.set_item("sequences", sequences)?;
        outcome.set_item("turn", turn)?;
        outcome.set_item("revision", revision + chunk.len() as i64)?;
        outcome.set_item("projection", last)?;
        outcome.set_item("segmentsStable", !last_slim)?;
        outcome.set_item("progress", progress)?;
        outcome.set_item("structural", structural)?;
        Ok(outcome)
    }

    fn py_int(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<i64> {
        py.import("builtins")?
            .getattr("int")?
            .call1((value,))?
            .extract()
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn task_event_rows_durable(
        py: Python<'_>,
        task_id: &str,
        entries: &Bound<'_, PyAny>,
        stamp_event_format_envelope: &Bound<'_, PyAny>,
        project_event_usage_for_storage: &Bound<'_, PyAny>,
        canonical_json: &Bound<'_, PyAny>,
        read_events: &Bound<'_, PyAny>,
    ) -> PyResult<(&'static str, String)> {
        let mut expected: std::collections::HashMap<i64, Vec<u8>> =
            std::collections::HashMap::new();
        for entry in entries.try_iter()? {
            let entry = entry?;
            let task_event = entry.getattr("task_event")?;
            let mut rows: Vec<Bound<'_, PyAny>> = Vec::new();
            if let Some(preceding) = get_or_none(&task_event, "preceding_events")? {
                if preceding.is_truthy()? {
                    for row in preceding.try_iter()? {
                        rows.push(row?);
                    }
                }
            }
            rows.push(task_event);
            for row in rows {
                let sequence = py_int(py, &row.get_item("sequence")?)?;
                let event = row.get_item("event")?;
                let projected = project_event_usage_for_storage.call1((event,))?;
                let stamped = stamp_event_format_envelope.call1((projected,))?;
                let canonical = canonical_json.call1((stamped,))?.extract::<Vec<u8>>()?;
                expected.insert(sequence, canonical);
            }
        }
        if expected.is_empty() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "min() arg is an empty sequence",
            ));
        }
        let first = *expected.keys().min().unwrap();
        let last = *expected.keys().max().unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item("since_event_id", first - 1)?;
        kwargs.set_item("limit", last - first + 1)?;
        kwargs.set_item("raise_on_error", true)?;
        let stored_rows = read_events.call((task_id,), Some(&kwargs))?;
        let mut stored: std::collections::HashMap<i64, Vec<u8>> = std::collections::HashMap::new();
        for row in stored_rows.try_iter()? {
            let row = row?;
            let event_id = py_int(py, &row.get_item("event_id")?)?;
            if expected.contains_key(&event_id) {
                let payload = row.get_item("payload")?;
                let canonical = canonical_json.call1((payload,))?.extract::<Vec<u8>>()?;
                stored.insert(event_id, canonical);
            }
        }
        if stored.is_empty() {
            return Ok(("missing", String::new()));
        }
        if stored == expected {
            return Ok(("durable", String::new()));
        }
        Ok((
            "conflict",
            "Turn event batch is partially durable; refusing to rebase it".to_owned(),
        ))
    }

    fn slice_entries<'py>(
        py: Python<'py>,
        pending: &Bound<'py, PyList>,
        start: usize,
        end: usize,
    ) -> PyResult<Bound<'py, PyList>> {
        let part = PyList::empty(py);
        let end = end.min(pending.len());
        for index in start.min(end)..end {
            part.append(pending.get_item(index)?)?;
        }
        Ok(part)
    }

    #[pyfunction]
    pub fn drive_task_event_batches(
        py: Python<'_>,
        entries: &Bound<'_, PyAny>,
        chunk: &Bound<'_, PyAny>,
        per_event: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let entries = entries.cast::<PyList>()?;
        let mut intervals: Vec<Bound<'_, PyList>> = vec![(entries.clone())];
        let mut batch_supported = true;
        while !intervals.is_empty() {
            let current = intervals.last().unwrap().clone();
            let pending = PyList::empty(py);
            for entry in current.iter() {
                if entry.getattr("outcome")?.is_none() {
                    pending.append(entry)?;
                }
            }
            if pending.is_empty() {
                intervals.pop();
                continue;
            }
            let committed;
            if batch_supported {
                let result = chunk.call1((&pending,))?;
                let result = result.cast::<PyTuple>()?;
                committed = result.get_item(0)?.is_truthy()?;
                batch_supported = result.get_item(1)?.is_truthy()?;
                let refused = result.get_item(2)?;
                if !refused.is_none() {
                    let refused_size = py_int(py, &refused)?;
                    let refused_size = usize::try_from(refused_size).unwrap_or(usize::MAX);
                    let half = refused_size / 2;
                    let tail = slice_entries(py, &pending, refused_size, pending.len())?;
                    let middle = slice_entries(py, &pending, half, refused_size)?;
                    let head = slice_entries(py, &pending, 0, half)?;
                    intervals.pop();
                    for part in [tail, middle, head] {
                        if !part.is_empty() {
                            intervals.push(part);
                        }
                    }
                    continue;
                }
            } else {
                committed = per_event.call1((&pending,))?.is_truthy()?;
            }
            if !committed {
                break;
            }
        }
        Ok(())
    }

    #[pymodule]
    fn tofu_turn_lifecycle(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(delta_text_fields, module)?)?;
        module.add_function(wrap_pyfunction!(later_turn_preview, module)?)?;
        module.add_function(wrap_pyfunction!(projection_injection_records, module)?)?;
        module.add_function(wrap_pyfunction!(projection_provenance, module)?)?;
        module.add_function(wrap_pyfunction!(is_batch_item_progress, module)?)?;
        module.add_function(wrap_pyfunction!(task_event_projection_is_progress, module)?)?;
        module.add_function(wrap_pyfunction!(merge_user_steer_records, module)?)?;
        module.add_function(wrap_pyfunction!(
            projection_with_committed_steer_authors,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(local_undo_available, module)?)?;
        module.add_function(wrap_pyfunction!(file_changes_block, module)?)?;
        module.add_function(wrap_pyfunction!(batch_round_key, module)?)?;
        module.add_function(wrap_pyfunction!(batch_progress_target, module)?)?;
        module.add_function(wrap_pyfunction!(merge_batch_progress, module)?)?;
        module.add_function(wrap_pyfunction!(trim_tool_round_copy, module)?)?;
        module.add_function(wrap_pyfunction!(trimmed_tool_rounds, module)?)?;
        module.add_function(wrap_pyfunction!(segments_without_round_mirror, module)?)?;
        module.add_function(wrap_pyfunction!(same_rows, module)?)?;
        module.add_function(wrap_pyfunction!(derive_history_rows, module)?)?;
        module.add_function(wrap_pyfunction!(is_frame_overflow_error, module)?)?;
        module.add_function(wrap_pyfunction!(is_settleable_budget_refusal, module)?)?;
        module.add_function(wrap_pyfunction!(refused_frame_is_loggable, module)?)?;
        module.add_function(wrap_pyfunction!(stamp_task_abort, module)?)?;
        module.add_function(wrap_pyfunction!(frame_projection, module)?)?;
        module.add_function(wrap_pyfunction!(prepare_task_event_batch_entry, module)?)?;
        module.add_function(wrap_pyfunction!(authority_lacks_turn_event_batch, module)?)?;
        module.add_function(wrap_pyfunction!(unknown_batch_prefix_length, module)?)?;
        module.add_function(wrap_pyfunction!(plan_task_event_batch_chunk, module)?)?;
        module.add_function(wrap_pyfunction!(classify_batch_error, module)?)?;
        module.add_function(wrap_pyfunction!(validate_batch_result, module)?)?;
        module.add_function(wrap_pyfunction!(unknown_batch_outcome, module)?)?;
        module.add_function(wrap_pyfunction!(task_event_rows_durable, module)?)?;
        module.add_function(wrap_pyfunction!(drive_task_event_batches, module)?)?;
        module.add_function(wrap_pyfunction!(task_projection_state, module)?)?;
        module.add_function(wrap_pyfunction!(executor_written_steers, module)?)?;
        module.add_function(wrap_pyfunction!(remember_task_projection_state, module)?)?;
        module.add_function(wrap_pyfunction!(task_projection_base, module)?)?;
        module.add_function(wrap_pyfunction!(task_projection_tail, module)?)?;
        module.add_function(wrap_pyfunction!(carried_evidence_reference, module)?)?;
        module.add_function(wrap_pyfunction!(projection_update_event_payload, module)?)?;
        module.add_function(wrap_pyfunction!(frame_projection_patch, module)?)?;
        Ok(())
    }
}
