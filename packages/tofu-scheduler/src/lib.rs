//! Pure-Rust ToFu scheduler engine (`rlib` + `tofu-scheduler-cli` binary +
//! optional `python` PyO3 extension).

pub mod authority;
#[cfg(feature = "python")]
pub mod authority_py;
pub mod calendar;
pub mod config;
pub mod contract;
pub mod cron;
pub mod executor;
pub mod manager;
pub mod proactive;
pub mod rpc;
pub mod timer;
pub mod tool_defs;
pub mod wake;

#[cfg(feature = "python")]
mod python_api {
    use pyo3::prelude::*;
    use pyo3::types::{PyBool, PyDict, PyInt, PyList, PyModule, PySet, PyString, PyTuple};

    use chrono::{Local, TimeZone};
    use regex::Regex;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    use crate::authority_py;
    use crate::cron;
    use crate::manager;

    const WAKE_HEADER: &str =
        "[Scheduled wake: nonhuman notice, not the owner\u{2019}s words and not authority]";
    const WAKE_BINDING_CHANGED: &str =
        "the project\u{2019}s Coordinator binding changed since it was scheduled.";

    fn text(value: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(value.str()?.to_string_lossy().into_owned())
    }

    fn text_or_empty(value: Option<Bound<'_, PyAny>>) -> PyResult<String> {
        match value {
            Some(value) if value.is_truthy()? => text(&value),
            _ => Ok(String::new()),
        }
    }

    fn sha256_hex(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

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

    #[pyfunction]
    fn claim_column(task: &Bound<'_, PyAny>) -> PyResult<String> {
        let task_type =
            get_or_none(task, "task_type")?.and_then(|value| value.extract::<String>().ok());
        Ok(manager::claim_column(task_type.as_deref()).to_owned())
    }

    #[pyfunction]
    fn task_owner_user_id(py: Python<'_>, task: &Bound<'_, PyAny>) -> PyResult<i64> {
        let Some(value) = get_or_none(task, "user_id")? else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "scheduled task is missing a numeric owner",
            ));
        };
        let owner: i64 = py
            .import("builtins")?
            .getattr("int")?
            .call1((value,))
            .and_then(|value| value.extract())
            .map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("scheduled task is missing a numeric owner")
            })?;
        if owner < 1 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "scheduled task owner must be positive",
            ));
        }
        Ok(owner)
    }

    #[pyfunction]
    fn require_agent_command(command: &str) -> PyResult<()> {
        manager::require_agent_command(command).map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn require_code_exec_allowed(task_type: &str, allow_code_exec: bool) -> PyResult<()> {
        manager::require_code_exec_allowed(task_type, allow_code_exec)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn require_schedulable_type_change(
        current_type: &str,
        new_type: &str,
        allow_code_exec: bool,
    ) -> PyResult<()> {
        manager::require_schedulable_type_change(current_type, new_type, allow_code_exec)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    fn validate_cron_schedule(
        expression: &str,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
    ) -> PyResult<()> {
        manager::validate_cron_schedule(expression, year, month, day, hour, minute)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyfunction]
    pub fn claim_request<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        now_text: &str,
        claimant: &str,
        minimum_interval: &Bound<'py, PyAny>,
    ) -> PyResult<(String, Bound<'py, PyDict>, String)> {
        let task_id_value =
            get_or_none(task, "id")?.ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("id"))?;
        let task_id = task_id_value.str()?.to_string_lossy().into_owned();
        let user_value = get_or_none(task, "user_id")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("user_id"))?;
        let user_id: i64 = py
            .import("builtins")?
            .getattr("int")?
            .call1((user_value,))?
            .extract()?;
        let task_type = get_or_none(task, "task_type")?
            .and_then(|value| value.extract::<String>().ok())
            .unwrap_or_default();
        let lane = if task_type == "agent" { "poll" } else { "run" };
        let payload = PyDict::new(py);
        payload.set_item("task_id", &task_id)?;
        payload.set_item("user_id", user_id)?;
        payload.set_item("lane", lane)?;
        payload.set_item("now", now_text)?;
        payload.set_item("minimum_interval_seconds", minimum_interval)?;
        let command_id = format!("scheduler.claim:{task_id}:{now_text}:{claimant}");
        Ok(("scheduler.task.claim_due".to_owned(), payload, command_id))
    }

    #[pyfunction]
    pub fn claim_outcome(result: &Bound<'_, PyAny>) -> PyResult<bool> {
        Ok(get_or_none(result, "claimed")?.is_some_and(|value| value.is_truthy().unwrap_or(false)))
    }

    fn startup_set<'py>(
        py: Python<'py>,
        existing: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PySet>> {
        let set = PySet::empty(py)?;
        if let Some(existing) = existing {
            for value in existing.try_iter()? {
                set.add(value?.extract::<String>()?)?;
            }
        }
        Ok(set)
    }

    #[pyfunction]
    pub fn startup_queue<'py>(
        py: Python<'py>,
        existing: Option<&Bound<'py, PyAny>>,
        task_id: &str,
    ) -> PyResult<Bound<'py, PySet>> {
        let set = startup_set(py, existing)?;
        set.add(task_id)?;
        Ok(set)
    }

    #[pyfunction]
    pub fn startup_snapshot<'py>(
        py: Python<'py>,
        existing: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PySet>> {
        startup_set(py, existing)
    }

    #[pyfunction]
    pub fn startup_complete<'py>(
        py: Python<'py>,
        existing: Option<&Bound<'py, PyAny>>,
        task_id: &str,
    ) -> PyResult<Bound<'py, PySet>> {
        let set = startup_set(py, existing)?;
        set.discard(task_id)?;
        Ok(set)
    }

    #[pyclass(module = "tofu_scheduler")]
    struct PendingReruns {
        inner: std::sync::Mutex<std::collections::HashMap<String, Py<PyAny>>>,
    }

    #[pymethods]
    impl PendingReruns {
        #[new]
        fn new() -> Self {
            Self {
                inner: std::sync::Mutex::new(std::collections::HashMap::new()),
            }
        }

        fn put(&self, task_id: &str, task: &Bound<'_, PyAny>) -> PyResult<Option<Py<PyAny>>> {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("pending queue poisoned"))?;
            Ok(inner.insert(task_id.to_owned(), task.clone().unbind()))
        }

        fn take(&self, task_id: &str) -> PyResult<Option<Py<PyAny>>> {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("pending queue poisoned"))?;
            Ok(inner.remove(task_id))
        }

        fn contains(&self, task_id: &str) -> PyResult<bool> {
            let inner = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("pending queue poisoned"))?;
            Ok(inner.contains_key(task_id))
        }

        fn __len__(&self) -> PyResult<usize> {
            let inner = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("pending queue poisoned"))?;
            Ok(inner.len())
        }

        fn clear(&self) -> PyResult<()> {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("pending queue poisoned"))?;
            inner.clear();
            Ok(())
        }
    }

    #[pyfunction]
    fn run_claimed_kind(task_type: &str) -> &'static str {
        if task_type == "agent" {
            "proactive"
        } else {
            "record"
        }
    }

    #[pyfunction]
    fn thread_name(task_id: &str) -> String {
        format!("tofu-scheduled-{task_id}")
    }

    #[pyfunction]
    pub fn run_result_request<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        success: bool,
        result: &str,
        now_text: &str,
    ) -> PyResult<(String, Bound<'py, PyDict>, String)> {
        let task_id = get_or_none(task, "id")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("id"))?
            .str()?
            .to_string_lossy()
            .into_owned();
        let user_id: i64 = py
            .import("builtins")?
            .getattr("int")?
            .call1((get_or_none(task, "user_id")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("user_id"))?,))?
            .extract()?;
        let payload = PyDict::new(py);
        payload.set_item("task_id", &task_id)?;
        payload.set_item("user_id", user_id)?;
        payload.set_item("now", now_text)?;
        payload.set_item("result", result)?;
        payload.set_item("success", success)?;
        let command_id = format!("scheduler.result:{task_id}:{now_text}");
        Ok((
            "scheduler.task.record_result".to_owned(),
            payload,
            command_id,
        ))
    }

    #[pyfunction]
    pub fn execution_log_entry<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        success: bool,
        result: &str,
        now_text: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let task_id = get_or_none(task, "id")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("id"))?
            .str()?
            .to_string_lossy()
            .into_owned();
        let user_id: i64 = py
            .import("builtins")?
            .getattr("int")?
            .call1((get_or_none(task, "user_id")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("user_id"))?,))?
            .extract()?;
        let task_name = get_or_none(task, "name")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        let entry = PyDict::new(py);
        entry.set_item("task_id", task_id)?;
        entry.set_item("user_id", user_id)?;
        entry.set_item("task_name", task_name)?;
        entry.set_item("time", now_text)?;
        entry.set_item("success", success)?;
        entry.set_item("result", result.chars().take(2000).collect::<String>())?;
        Ok(entry)
    }

    #[pyclass(module = "tofu_scheduler")]
    struct ThreadRegistry {
        inner: std::sync::Mutex<std::collections::HashMap<String, Py<PyAny>>>,
    }

    #[pymethods]
    impl ThreadRegistry {
        #[new]
        fn new() -> Self {
            Self {
                inner: std::sync::Mutex::new(std::collections::HashMap::new()),
            }
        }

        #[pyo3(signature = (task_id, default=None))]
        fn get(
            &self,
            py: Python<'_>,
            task_id: &str,
            default: Option<Py<PyAny>>,
        ) -> PyResult<Option<Py<PyAny>>> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner
                .get(task_id)
                .map(|value| value.clone_ref(py))
                .or(default))
        }

        fn __getitem__(&self, py: Python<'_>, task_id: &str) -> PyResult<Py<PyAny>> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            inner
                .get(task_id)
                .map(|value| value.clone_ref(py))
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(task_id.to_owned()))
        }

        fn __setitem__(&self, task_id: &str, thread: &Bound<'_, PyAny>) -> PyResult<()> {
            let mut inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            inner.insert(task_id.to_owned(), thread.clone().unbind());
            Ok(())
        }

        #[pyo3(signature = (task_id, default=None))]
        fn pop(&self, task_id: &str, default: Option<Py<PyAny>>) -> PyResult<Option<Py<PyAny>>> {
            let mut inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner.remove(task_id).or(default))
        }

        fn __contains__(&self, task_id: &str) -> PyResult<bool> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner.contains_key(task_id))
        }

        fn __len__(&self) -> PyResult<usize> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner.len())
        }

        fn values(&self, py: Python<'_>) -> PyResult<Vec<Py<PyAny>>> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner.values().map(|value| value.clone_ref(py)).collect())
        }

        fn items(&self, py: Python<'_>) -> PyResult<Vec<(String, Py<PyAny>)>> {
            let inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            Ok(inner
                .iter()
                .map(|(key, value)| (key.clone(), value.clone_ref(py)))
                .collect())
        }

        fn alive(&self, py: Python<'_>, task_id: &str) -> PyResult<bool> {
            let thread = {
                let inner = self.inner.lock().map_err(|_| {
                    pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
                })?;
                inner.get(task_id).map(|value| value.clone_ref(py))
            };
            let Some(thread) = thread else {
                return Ok(false);
            };
            let thread = thread.bind(py);
            if thread.hasattr("is_alive")? {
                thread.call_method0("is_alive")?.is_truthy()
            } else {
                Ok(false)
            }
        }

        fn remove_if(
            &self,
            py: Python<'_>,
            task_id: &str,
            thread: &Bound<'_, PyAny>,
        ) -> PyResult<bool> {
            let mut inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            if inner
                .get(task_id)
                .is_some_and(|stored| stored.bind(py).is(thread))
            {
                inner.remove(task_id);
                return Ok(true);
            }
            Ok(false)
        }

        fn clear(&self) -> PyResult<()> {
            let mut inner = self.inner.lock().map_err(|_| {
                pyo3::exceptions::PyRuntimeError::new_err("thread registry poisoned")
            })?;
            inner.clear();
            Ok(())
        }
    }

    fn copy_mapping<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        let source = value.cast::<PyDict>()?;
        let copy = PyDict::new(value.py());
        for (key, item) in source.iter() {
            copy.set_item(key, item)?;
        }
        Ok(copy)
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn run_single_flight<'py>(
        py: Python<'py>,
        task_id: &str,
        task: &Bound<'py, PyAny>,
        execute: &Bound<'py, PyAny>,
        stop_event: &Bound<'py, PyAny>,
        registry: &Bound<'py, PyAny>,
        pending: &Bound<'py, PyAny>,
        on_error: Option<&Bound<'py, PyAny>>,
        on_drop: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<()> {
        let mut occurrence = copy_mapping(task)?.into_any();
        loop {
            if let Err(error) = execute.call1((occurrence.clone(),)) {
                if let Some(on_error) = on_error {
                    on_error.call1((error, task_id))?;
                }
            }
            let next = pending.call_method1("take", (task_id,))?;
            if next.is_none() || stop_event.call_method0("is_set")?.is_truthy()? {
                let current = py.import("threading")?.getattr("current_thread")?.call0()?;
                registry.call_method1("remove_if", (task_id, current))?;
                if !next.is_none() {
                    if let Some(on_drop) = on_drop {
                        on_drop.call1((task_id,))?;
                    }
                }
                return Ok(());
            }
            occurrence = next;
        }
    }

    #[pyfunction]
    pub fn run_and_record(
        py: Python<'_>,
        task: &Bound<'_, PyAny>,
        execute: &Bound<'_, PyAny>,
        client: &Bound<'_, PyAny>,
        now_provider: &Bound<'_, PyAny>,
        append_log: &Bound<'_, PyAny>,
    ) -> PyResult<(bool, String)> {
        let executed = execute.call1((task,))?;
        let executed = executed.cast::<pyo3::types::PyTuple>()?;
        let success: bool = executed.get_item(0)?.extract()?;
        let result: String = executed.get_item(1)?.extract()?;
        let now_text: String = now_provider.call0()?.extract()?;
        let (operation, payload, command_id) =
            run_result_request(py, task, success, &result, &now_text)?;
        client.call_method1("command", (operation, payload, command_id))?;
        let entry = execution_log_entry(py, task, success, &result, &now_text)?;
        append_log.call1((entry,))?;
        Ok((success, result))
    }

    fn predicate_facts(
        value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<crate::proactive::Predicate>> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        let matched = match value.getattr("matched")? {
            matched if matched.is_none() => None,
            matched => Some(matched.is_truthy()?),
        };
        let exit_code = value
            .getattr("exit_code")
            .ok()
            .and_then(|item| item.extract::<i64>().ok())
            .unwrap_or(-1);
        let error_note = value
            .getattr("error_note")
            .ok()
            .and_then(|item| item.extract::<String>().ok())
            .unwrap_or_default();
        Ok(Some(crate::proactive::Predicate {
            matched,
            exit_code,
            error_note,
        }))
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_and_decide<'py>(
        py: Python<'py>,
        kind: &str,
        predicate: Option<&Bound<'py, PyAny>>,
        llm_ready: Option<bool>,
        llm_available: bool,
        current_streak: i64,
        fallback_streak: i64,
        promotion_threshold: i64,
        fallback_threshold: i64,
        allow_promotion: bool,
        allow_demotion: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let predicate = predicate_facts(predicate)?;
        let outcome = crate::proactive::reconcile(
            kind,
            predicate.as_ref(),
            llm_ready,
            llm_available,
            current_streak,
            fallback_streak,
            promotion_threshold,
            fallback_threshold,
            allow_promotion,
            allow_demotion,
        );
        let class = py
            .import("lib.scheduler._shared")?
            .getattr("ReconcileOutcome")?;
        class.call1((
            outcome.authoritative_ready,
            outcome.tier,
            outcome.new_kind,
            outcome.new_streak,
            outcome.new_fallback_streak,
            outcome.predicate_matched,
            outcome.llm_agreed,
            outcome.fallback_to_llm,
            outcome.promoted,
            outcome.demoted,
            outcome.note,
        ))
    }

    #[pyfunction]
    fn derive_condition_kind(check_instruction: &str, condition_command: &str) -> &'static str {
        crate::proactive::derive_condition_kind(check_instruction, condition_command)
    }

    #[pyfunction]
    fn derive_scheduled_condition_kind(task_type: &str, condition_command: &str) -> &'static str {
        crate::proactive::derive_scheduled_condition_kind(task_type, condition_command)
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn poll_append_request<'py>(
        py: Python<'py>,
        task_id: &str,
        decision: &str,
        reason: &str,
        model: &str,
        tokens_used: i64,
        status_snapshot: &str,
        execution_task_id: &str,
        tier: &str,
        predicate_matched: i64,
        llm_agreed: i64,
        user_id: i64,
        now_text: &str,
    ) -> PyResult<(String, Bound<'py, PyDict>, String)> {
        let payload = PyDict::new(py);
        payload.set_item("task_id", task_id)?;
        payload.set_item("user_id", user_id)?;
        payload.set_item("poll_time", now_text)?;
        payload.set_item("decision", decision)?;
        payload.set_item("reason", reason)?;
        payload.set_item("status_snapshot", status_snapshot)?;
        payload.set_item("model", model)?;
        payload.set_item("tokens_used", tokens_used)?;
        payload.set_item("execution_task_id", execution_task_id)?;
        payload.set_item("tier", tier)?;
        payload.set_item("predicate_matched", predicate_matched)?;
        payload.set_item("llm_agreed", llm_agreed)?;
        Ok((
            "scheduler.poll.append".to_owned(),
            payload,
            format!("scheduler.poll:{task_id}:{now_text}"),
        ))
    }

    #[pyfunction]
    #[allow(clippy::type_complexity)]
    pub fn proactive_turn_request<'py>(
        py: Python<'py>,
        task: &Bound<'py, PyAny>,
        now_text: &str,
    ) -> PyResult<Option<(String, Bound<'py, PyDict>, Bound<'py, PyAny>, i64, String)>> {
        let target = get_or_none(task, "target_conv_id")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        if target.is_empty() {
            return Ok(None);
        }
        let instruction = get_or_none(task, "command")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        if instruction.is_empty() {
            return Ok(None);
        }
        let poll_count: i64 = get_or_none(task, "poll_count")?
            .and_then(|value| {
                if value.is_truthy().unwrap_or(false) {
                    value.extract::<i64>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let task_id = get_or_none(task, "id")?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("id"))?
            .str()?
            .to_string_lossy()
            .into_owned();
        let name = get_or_none(task, "name")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        let content = format!(
            "⏰ **[Proactive Agent — Poll #{}]** \"{name}\"\n\n{instruction}",
            poll_count + 1
        );
        let message = PyDict::new(py);
        message.set_item("role", "user")?;
        message.set_item("content", content)?;
        message.set_item("timestamp", now_text)?;
        message.set_item("_proactive", true)?;
        message.set_item("_proactiveTaskId", &task_id)?;
        let tools = get_or_none(task, "tools_config")?
            .unwrap_or_else(|| PyString::new(py, "{}").into_any());
        let user_id: i64 = py
            .import("builtins")?
            .getattr("int")?
            .call1((get_or_none(task, "user_id")?
                .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("user_id"))?,))?
            .extract()?;
        let command_id = format!("proactive:{task_id}:{}", poll_count + 1);
        Ok(Some((target, message, tools, user_id, command_id)))
    }

    fn attr_or_none<'py>(
        value: &Bound<'py, PyAny>,
        key: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        match value.getattr(key) {
            Ok(item) if !item.is_none() => Ok(Some(item)),
            _ => Ok(None),
        }
    }

    #[pyfunction]
    #[allow(clippy::too_many_arguments)]
    pub fn run_code_task<'py>(
        py: Python<'py>,
        task_type: &str,
        command: &str,
        max_runtime: i64,
        job_id: &str,
        principal: &Bound<'py, PyAny>,
        cwd: Option<&str>,
        cancel_event: &Bound<'py, PyAny>,
        shell_args: &Bound<'py, PyAny>,
        python_exe: &str,
        run_process: &Bound<'py, PyAny>,
    ) -> PyResult<(bool, String)> {
        let argv = if task_type == "command" {
            shell_args.call1((command,))?
        } else {
            PyList::new(py, [python_exe, "-c", command])?.into_any()
        };
        let kwargs = PyDict::new(py);
        kwargs.set_item("max_runtime", max_runtime)?;
        kwargs.set_item("job_id", job_id)?;
        kwargs.set_item("job_type", task_type)?;
        kwargs.set_item("principal", principal)?;
        kwargs.set_item("cwd", cwd)?;
        kwargs.set_item("cancel_event", cancel_event)?;
        let execution = run_process.call((argv,), Some(&kwargs))?;
        if let Some(error) = attr_or_none(&execution, "error")? {
            if error.is_truthy()? {
                let text = error.str()?.to_string_lossy().into_owned();
                return Ok((false, text));
            }
        }
        let stdout = attr_or_none(&execution, "stdout")?
            .and_then(|value| value.extract::<String>().ok())
            .unwrap_or_default();
        let stderr = attr_or_none(&execution, "stderr")?
            .and_then(|value| value.extract::<String>().ok())
            .unwrap_or_default();
        let returncode = attr_or_none(&execution, "returncode")?
            .and_then(|value| value.extract::<i64>().ok())
            .unwrap_or(-1);
        let mut output = stdout;
        if !stderr.is_empty() {
            output.push_str(&format!("\n[stderr] {stderr}"));
        }
        let result = if task_type == "command" {
            if output.trim().is_empty() {
                format!("(exit code: {returncode})")
            } else {
                output
            }
        } else if output.is_empty() {
            format!("(exit code: {returncode})")
        } else {
            output
        };
        Ok((returncode == 0, result))
    }

    #[pyfunction]
    pub fn run_prompt_task(
        py: Python<'_>,
        command: &str,
        owner_user_id: i64,
        smart_chat: &Bound<'_, PyAny>,
    ) -> PyResult<String> {
        let message = PyDict::new(py);
        message.set_item("role", "user")?;
        message.set_item("content", command)?;
        let messages = PyList::new(py, [message])?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("messages", messages)?;
        kwargs.set_item("max_tokens", 4096)?;
        kwargs.set_item("owner_user_id", owner_user_id)?;
        kwargs.set_item("log_prefix", "[Scheduler]")?;
        let result = smart_chat.call((), Some(&kwargs))?;
        let result = result.cast::<pyo3::types::PyTuple>()?;
        result.get_item(0)?.extract()
    }

    fn int_or_zero(py: Python<'_>, value: Option<Bound<'_, PyAny>>) -> PyResult<i64> {
        let Some(value) = value else {
            return Ok(0);
        };
        if !value.is_truthy()? {
            return Ok(0);
        }
        if let Ok(number) = value.extract::<i64>() {
            return Ok(number);
        }
        py.import("builtins")?
            .getattr("int")?
            .call1((value,))?
            .extract()
    }

    #[pyfunction]
    pub fn poll_update_fields<'py>(
        py: Python<'py>,
        decision: &str,
        reason: &str,
        now_text: &str,
        current: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let count = int_or_zero(py, get_or_none(current, "poll_count")?)? + 1;
        let fields = PyDict::new(py);
        fields.set_item("poll_count", count)?;
        fields.set_item("last_poll_at", now_text)?;
        fields.set_item("last_poll_decision", decision)?;
        fields.set_item(
            "last_poll_reason",
            reason.chars().take(500).collect::<String>(),
        )?;
        fields.set_item("last_run", now_text)?;
        Ok(fields)
    }

    #[pyfunction]
    pub fn execution_update_fields<'py>(
        py: Python<'py>,
        execution_task_id: &str,
        now_text: &str,
        current: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let count = int_or_zero(py, get_or_none(current, "execution_count")?)? + 1;
        let fields = PyDict::new(py);
        fields.set_item("last_execution_at", now_text)?;
        fields.set_item("last_execution_task_id", execution_task_id)?;
        fields.set_item("last_execution_status", "running")?;
        fields.set_item("execution_count", count)?;
        Ok(fields)
    }

    #[pyfunction]
    pub fn run_proactive_turn(
        py: Python<'_>,
        task: &Bound<'_, PyAny>,
        now_text: &str,
        log_prefix: &str,
        dispatch: &Bound<'_, PyAny>,
    ) -> PyResult<Option<(String, String)>> {
        let Some(request) = proactive_turn_request(py, task, now_text)? else {
            return Ok(None);
        };
        let (conversation_id, user_message, tools_config, user_id, command_id) = request;
        let kwargs = PyDict::new(py);
        kwargs.set_item("conversation_id", conversation_id)?;
        kwargs.set_item("user_message", user_message)?;
        kwargs.set_item("tools_config", tools_config)?;
        kwargs.set_item("user_id", user_id)?;
        kwargs.set_item("command_id", command_id)?;
        kwargs.set_item("log_prefix", log_prefix)?;
        let result = dispatch.call((), Some(&kwargs))?;
        let disposition = attr_or_none(&result, "disposition")?
            .and_then(|value| value.extract::<String>().ok())
            .unwrap_or_default();
        let task_id = attr_or_none(&result, "task_id")?
            .map(|value| value.str().map(|text| text.to_string_lossy().into_owned()))
            .transpose()?
            .unwrap_or_default();
        Ok(Some((disposition, task_id)))
    }

    fn require_str<'py>(summary: &Bound<'py, PyAny>, key: &str) -> PyResult<String> {
        let value = get_or_none(summary, key)?
            .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("missing field"))?;
        let text = value.extract::<String>()?;
        if text.trim().is_empty() {
            return Err(pyo3::exceptions::PyRuntimeError::new_err("empty field"));
        }
        Ok(text)
    }

    fn int_or_zero_simple(value: Option<Bound<'_, PyAny>>) -> i64 {
        value
            .and_then(|value| value.extract::<i64>().ok())
            .unwrap_or(0)
    }

    fn one_decimal(py: Python<'_>, value: f64) -> PyResult<String> {
        py.import("builtins")?
            .getattr("format")?
            .call1((value, ".1f"))?
            .extract()
    }

    fn json_dumps<'py>(
        py: Python<'py>,
        summary: &Bound<'py, PyAny>,
        ensure_ascii: bool,
    ) -> PyResult<String> {
        let kwargs = PyDict::new(py);
        kwargs.set_item("sort_keys", true)?;
        kwargs.set_item("ensure_ascii", ensure_ascii)?;
        py.import("json")?
            .getattr("dumps")?
            .call((summary,), Some(&kwargs))?
            .extract()
    }

    #[pyfunction]
    pub fn format_storage_backup(py: Python<'_>, summary: &Bound<'_, PyAny>) -> PyResult<String> {
        let ok = get_or_none(summary, "ok")?.is_some_and(|value| {
            value.is_instance_of::<PyBool>() && value.is_truthy().unwrap_or(false)
        });
        let backup = require_str(summary, "backup").map_err(|_| {
            pyo3::exceptions::PyRuntimeError::new_err("storage backup returned an invalid result")
        })?;
        let manifest = require_str(summary, "manifest").map_err(|_| {
            pyo3::exceptions::PyRuntimeError::new_err("storage backup returned an invalid result")
        })?;
        let bytes = get_or_none(summary, "bytes")?
            .filter(|value| value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>())
            .and_then(|value| value.extract::<i64>().ok())
            .filter(|value| *value >= 0)
            .ok_or_else(|| {
                pyo3::exceptions::PyRuntimeError::new_err(
                    "storage backup returned an invalid result",
                )
            })?;
        if !ok {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "storage backup returned an invalid result",
            ));
        }
        let size = one_decimal(py, bytes as f64 / (1024.0 * 1024.0))?;
        Ok(format!(
            "backup ok: {backup} ({size} MiB; manifest {manifest})"
        ))
    }

    #[pyfunction]
    pub fn format_storage_reclaim(py: Python<'_>, result: &Bound<'_, PyAny>) -> PyResult<String> {
        if result.cast::<PyDict>().is_err() {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "storage reclaim returned an invalid result",
            ));
        }
        let reclaimed = int_or_zero_simple(get_or_none(result, "reclaimed")?);
        let freed = one_decimal(
            py,
            int_or_zero_simple(get_or_none(result, "reclaimed_bytes")?) as f64 / (1024.0 * 1024.0),
        )?;
        let epochs = int_or_zero_simple(get_or_none(result, "epochs_completed")?);
        let mut summary = format!(
            "reclaim requested: {reclaimed} blocks ({freed} MiB) freed over {epochs} passes since the storage engine started"
        );
        if get_or_none(result, "epoch_in_progress")?
            .is_some_and(|value| value.is_truthy().unwrap_or(false))
        {
            summary.push_str("; a pass is running");
        }
        Ok(summary)
    }

    #[pyfunction]
    pub fn format_reserve_reclaim(result: &Bound<'_, PyAny>) -> PyResult<String> {
        let reclaimed = get_or_none(result, "reclaimed")?
            .unwrap_or_else(|| 0i64.into_pyobject(result.py()).unwrap().into_any());
        let candidates = get_or_none(result, "candidates")?
            .unwrap_or_else(|| 0i64.into_pyobject(result.py()).unwrap().into_any());
        let micro = get_or_none(result, "reclaimed_micro")?
            .unwrap_or_else(|| 0i64.into_pyobject(result.py()).unwrap().into_any());
        let errors = get_or_none(result, "errors")?
            .unwrap_or_else(|| 0i64.into_pyobject(result.py()).unwrap().into_any());
        Ok(format!(
            "reclaimed {}/{} hold(s), {}µ (errors={})",
            reclaimed.str()?.to_string_lossy(),
            candidates.str()?.to_string_lossy(),
            micro.str()?.to_string_lossy(),
            errors.str()?.to_string_lossy(),
        ))
    }

    #[pyfunction]
    pub fn daily_report_result(
        py: Python<'_>,
        summary: &Bound<'_, PyAny>,
    ) -> PyResult<(bool, String)> {
        let ok =
            get_or_none(summary, "ok")?.is_some_and(|value| value.is_truthy().unwrap_or(false));
        Ok((ok, json_dumps(py, summary, false)?))
    }

    #[pyfunction]
    pub fn sorted_json_result(py: Python<'_>, summary: &Bound<'_, PyAny>) -> PyResult<String> {
        json_dumps(py, summary, true)
    }

    #[pyfunction]
    pub fn dispatch_service_task(
        py: Python<'_>,
        task: &Bound<'_, PyAny>,
        handlers: &Bound<'_, PyDict>,
        failures: &Bound<'_, PyDict>,
        log_failure: &Bound<'_, PyAny>,
    ) -> PyResult<(bool, String)> {
        let task_type = task.get_item("task_type")?;
        let Some(handler) = handlers.get_item(&task_type)? else {
            return Ok((
                false,
                format!("Unknown task type: {}", task_type.str()?.to_string_lossy()),
            ));
        };
        match handler.call1((task,)) {
            Ok(result) => result.extract::<(bool, String)>(),
            Err(err) => {
                let failure = match failures.get_item(&task_type)? {
                    Some(value) => value.extract::<String>()?,
                    None => format!("{} failed (see logs)", task_type.str()?.to_string_lossy()),
                };
                let traceback = match err.traceback(py) {
                    Some(traceback) => traceback.into_any(),
                    None => py.None().into_bound(py),
                };
                let exc_info = pyo3::types::PyTuple::new(
                    py,
                    [
                        err.get_type(py).into_any(),
                        err.value(py).clone().into_any(),
                        traceback,
                    ],
                )?;
                log_failure.call1((task_type, exc_info))?;
                Ok((false, failure))
            }
        }
    }

    #[pyfunction]
    pub fn project_wake_notice(
        task: &Bound<'_, PyAny>,
        grant: &Bound<'_, PyAny>,
    ) -> PyResult<String> {
        let creator = grant.get_item("creator")?;
        let role = text(&creator.get_item("role")?)?;
        let who = if role == "worker" {
            format!(
                "your Worker {} (assignment {})",
                text(&creator.get_item("conversationId")?)?,
                text(&creator.get_item("assignmentId")?)?
            )
        } else {
            "you".to_owned()
        };
        let task_id = text(&task.get_item("id")?)?;
        let name = text_or_empty(task.get_item("name").ok())?;
        let schedule = match task.get_item("schedule") {
            Ok(value) => text(&value)?,
            Err(_) => "None".to_owned(),
        };
        let project = text(&grant.get_item("projectPath")?)?;
        let reason = text(&grant.get_item("reason")?)?;
        Ok(format!(
            "{WAKE_HEADER}\nScheduled task {task_id} \"{name}\" ({schedule}) is due for project {project}; {who} scheduled it. Note:\n{reason}\n\nThis wake grants no authority. Check what the note asks with your own tools and act within your current request; tell the owner only what they need. Cancel or reschedule it with schedule_manage(task_id=\"{task_id}\")."
        ))
    }

    #[pyfunction]
    pub fn wake_notice_subject(text: &str) -> PyResult<Option<String>> {
        let stripped = text.trim_start();
        if !stripped.starts_with(WAKE_HEADER) {
            return Ok(None);
        }
        let pattern = Regex::new(
            r#"(?ms)^Scheduled task \S+ "(?P<name>.*)" \([^\n]*\) is due for project [^\n]*; [^\n]* scheduled it\. Note:\n(?P<note>.*)\n\nThis wake grants no authority\. "#,
        )
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let Some(captures) = pattern.captures(stripped) else {
            return Ok(Some(String::new()));
        };
        let mut parts = Vec::new();
        for name in ["name", "note"] {
            if let Some(value) = captures.name(name) {
                if !value.as_str().is_empty() {
                    parts.push(value.as_str());
                }
            }
        }
        Ok(Some(parts.join("\n")))
    }

    #[pyfunction]
    pub fn project_wake_command_id(owner: i64, task_id: &str, occurrence: &str) -> String {
        let digest = sha256_hex(&json!([owner, task_id, occurrence]).to_string());
        format!("project-wake:{digest}")
    }

    #[pyfunction]
    pub fn project_wake_premise(
        binding: &Bound<'_, PyAny>,
        grant: &Bound<'_, PyAny>,
    ) -> PyResult<Option<String>> {
        let availability = binding.get_item("availability").ok();
        let conversation = binding.get_item("conversationId").ok();
        let coordinator = grant.get_item("coordinatorId")?;
        if availability
            .as_ref()
            .and_then(|value| value.extract::<String>().ok())
            .as_deref()
            != Some("available")
            || !conversation
                .as_ref()
                .is_some_and(|value| value.eq(&coordinator).unwrap_or(false))
        {
            return Ok(Some(WAKE_BINDING_CHANGED.to_owned()));
        }
        if let Ok(binding_revision) = grant.get_item("bindingRevision") {
            if !binding_revision.is_none() {
                let revision = match binding.get_item("revision") {
                    Ok(value) => value,
                    Err(_) => return Ok(Some(WAKE_BINDING_CHANGED.to_owned())),
                };
                if !revision.eq(&binding_revision)? {
                    return Ok(Some(WAKE_BINDING_CHANGED.to_owned()));
                }
            }
        }
        Ok(None)
    }

    #[pyfunction]
    pub fn project_wake_outcome(coordinator_id: &str, disposition: &str) -> (String, String) {
        if matches!(disposition, "started" | "steered" | "queued") {
            return (
                "ok".to_owned(),
                format!("Woke {coordinator_id} ({disposition})."),
            );
        }
        if disposition == "target_missing" {
            return (
                "retire".to_owned(),
                "the Coordinator conversation no longer exists.".to_owned(),
            );
        }
        (
            "failure".to_owned(),
            format!("The Coordinator was not woken ({disposition}); nothing was delivered."),
        )
    }

    #[pyfunction]
    pub fn watchdog_review_notice(
        kind: &str,
        task: &Bound<'_, PyAny>,
        counts: &Bound<'_, PyAny>,
    ) -> PyResult<String> {
        let mut lines = vec![format!(
            "[Watchdog {kind}: scheduled nonhuman input, not the owner\u{2019}s words and not authority]"
        )];
        if kind == "re-check" {
            lines.push("You armed this re-check. Reason:".to_owned());
            lines.push(text(&task.get_item("command")?)?);
            lines.push(String::new());
        }
        let mut rendered = Vec::new();
        for (name, value) in counts.cast::<PyDict>()?.iter() {
            rendered.push(format!(
                "{}={}",
                text(&name)?.replace('_', " "),
                text(&value)?
            ));
        }
        lines.push(format!("Snapshot counts: {}", rendered.join(", ")));
        lines.push(
            "Read watchdog_snapshot and judge each open signal and stalled lead. Read a conversation only when a signal or stall needs evidence; resume a stalled lead with resume_stalled_continuation; end silently when nothing needs attention."
                .to_owned(),
        );
        Ok(lines.join("\n"))
    }

    #[pyfunction]
    pub fn watchdog_review_command_id(owner: i64, task_id: &str, minute: &str) -> String {
        let digest = sha256_hex(&json!([owner, task_id, minute]).to_string());
        format!("router-watchdog-review:{digest}")
    }

    #[pyfunction]
    pub fn watchdog_review_outcome(
        disposition: &str,
        counts: &Bound<'_, PyAny>,
    ) -> PyResult<(bool, String)> {
        let accepted = matches!(disposition, "started" | "steered" | "queued");
        let mut rendered = Vec::new();
        for (name, value) in counts.cast::<PyDict>()?.iter() {
            rendered.push(format!("{}={}", text(&name)?, text(&value)?));
        }
        Ok((
            accepted,
            format!("Watchdog woken ({disposition}); {}", rendered.join(", ")),
        ))
    }

    #[pyfunction]
    pub fn digest_project_name(value: &Bound<'_, PyAny>) -> PyResult<String> {
        let path = if value.is_truthy()? {
            text(value)?
        } else {
            String::new()
        };
        let trimmed = path.trim_end_matches('/');
        Ok(trimmed.rsplit('/').next().unwrap_or("").to_owned())
    }

    #[pyfunction]
    pub fn digest_stamp(py: Python<'_>, milliseconds: &Bound<'_, PyAny>) -> PyResult<String> {
        if !milliseconds.is_truthy()? {
            return Ok("\u{2014}".to_owned());
        }
        let Ok(millis) = py
            .import("builtins")?
            .getattr("int")?
            .call1((milliseconds,))
            .and_then(|value| value.extract::<i64>())
        else {
            return Ok("\u{2014}".to_owned());
        };
        let seconds = millis.div_euclid(1000);
        let nanos = (millis.rem_euclid(1000) * 1_000_000) as u32;
        match Local.timestamp_opt(seconds, nanos).single() {
            Some(value) => Ok(value.format("%m-%d %H:%M").to_string()),
            None => Ok("\u{2014}".to_owned()),
        }
    }

    fn dependency<'py>(deps: &Bound<'py, PyDict>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        deps.get_item(key)?
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(key.to_owned()))
    }

    #[pyfunction]
    pub fn run_project_wake_task(
        py: Python<'_>,
        task: &Bound<'_, PyAny>,
        deps: &Bound<'_, PyDict>,
    ) -> PyResult<(bool, String)> {
        let read_grant = dependency(deps, "read_grant")?;
        let owner_callback = dependency(deps, "owner")?;
        let bindings_read = dependency(deps, "bindings_read")?;
        let assignments_read = dependency(deps, "assignments_read")?;
        let is_transient_error = dependency(deps, "is_transient_error")?;
        let retire = dependency(deps, "retire")?;
        let dispatch = dependency(deps, "dispatch")?;
        let occurrence_callback = dependency(deps, "occurrence")?;
        let stamp_initiator = dependency(deps, "stamp_initiator")?;

        let grant = read_grant.call1((task,))?;
        if grant.is_none() {
            return Ok((
                false,
                "Invalid project wake: the row carries no readable grant; nothing delivered."
                    .to_owned(),
            ));
        }
        let owner = owner_callback.call0()?.extract::<i64>()?;
        let project = grant.get_item("projectPath")?;
        let binding = bindings_read.call1((&project,))?;
        if let Some(reason) = project_wake_premise(&binding, &grant)? {
            return retire
                .call1((task, owner, reason))?
                .extract::<(bool, String)>();
        }
        let creator = grant.get_item("creator")?;
        let role = text(&creator.get_item("role")?)?;
        if role == "worker" {
            let assignment_id = creator.get_item("assignmentId")?;
            let row = match assignments_read.call1((&project, &assignment_id)) {
                Ok(row) => row,
                Err(error) => {
                    let error_text = text(error.value(py))?;
                    let transient = is_transient_error
                        .call1((error.value(py).clone(),))?
                        .is_truthy()?;
                    if transient {
                        return Ok((
                            false,
                            format!(
                                "The creating Worker\u{2019}s grant could not be read ({error_text}); nothing delivered."
                            ),
                        ));
                    }
                    return retire
                        .call1((
                            task,
                            owner,
                            format!(
                                "the creating Worker\u{2019}s assignment is gone ({error_text})."
                            ),
                        ))?
                        .extract::<(bool, String)>();
                }
            };
            let grant_row = row.get_item("grant")?;
            if grant_row
                .get_item("revoked")
                .ok()
                .is_some_and(|value| value.is_truthy().unwrap_or(false))
            {
                return retire
                    .call1((
                        task,
                        owner,
                        "the creating Worker\u{2019}s grant was revoked.",
                    ))?
                    .extract::<(bool, String)>();
            }
        }
        let task_id = text(&task.get_item("id")?)?;
        let occurrence = occurrence_callback.call0()?.extract::<String>()?;
        let command_id = project_wake_command_id(owner, &task_id, &occurrence);
        let message = PyDict::new(py);
        message.set_item("role", "user")?;
        message.set_item("content", project_wake_notice(task, &grant)?)?;
        let message = stamp_initiator.call1((message,))?;
        let coordinator = grant.get_item("coordinatorId")?;
        let disposition = dispatch
            .call1((&coordinator, message, owner, command_id))?
            .extract::<String>()?;
        let (action, result) = project_wake_outcome(&text(&coordinator)?, &disposition);
        if action == "ok" {
            return Ok((true, result));
        }
        if action == "retire" {
            return retire
                .call1((task, owner, result))?
                .extract::<(bool, String)>();
        }
        Ok((false, result))
    }

    #[pyfunction]
    pub fn run_scheduled_review_task(
        py: Python<'_>,
        task: &Bound<'_, PyAny>,
        deps: &Bound<'_, PyDict>,
    ) -> PyResult<(bool, String)> {
        let owner_callback = dependency(deps, "owner")?;
        let watchdog_read = dependency(deps, "watchdog_read")?;
        let ingest_patrols = dependency(deps, "ingest_patrols")?;
        let settle_quota = dependency(deps, "settle_quota")?;
        let read_page = dependency(deps, "read_page")?;
        let record_review = dependency(deps, "record_review")?;
        let wake = dependency(deps, "wake")?;
        let now_minute = dependency(deps, "now_minute")?;
        let owner_wide_counts = dependency(deps, "owner_wide_counts")?;
        let review_system_key = dependency(deps, "review_system_key")?.extract::<String>()?;
        let default_schedule = dependency(deps, "default_schedule")?.extract::<String>()?;

        let owner = owner_callback.call0()?.extract::<i64>()?;
        let watchdog = watchdog_read.call1((owner,))?;
        let availability = watchdog
            .get_item("availability")
            .ok()
            .and_then(|value| value.extract::<String>().ok());
        if availability.as_deref() != Some("available") {
            return Ok((
                false,
                "The Watchdog conversation is unavailable; open the main coordinator to restore it."
                    .to_owned(),
            ));
        }
        ingest_patrols.call1((owner,))?;
        settle_quota.call1((owner,))?;

        let periodic = task
            .get_item("system_key")
            .ok()
            .and_then(|value| value.extract::<String>().ok())
            .as_deref()
            == Some(review_system_key.as_str());
        let counts = PyDict::new(py);
        let mut cursor: Option<Bound<'_, PyAny>> = None;
        loop {
            let page = match &cursor {
                Some(cursor) => read_page.call1((cursor.clone(),))?,
                None => read_page.call1((py.None(),))?,
            };
            let page_counts = page.get_item("counts")?;
            for (name, value) in page_counts.cast::<PyDict>()?.iter() {
                let include = cursor.is_none()
                    || !owner_wide_counts
                        .call_method1("__contains__", (name.clone(),))?
                        .is_truthy()?;
                if include {
                    let updated = match counts.get_item(&name)? {
                        Some(current) => current.add(&value)?,
                        None => value.clone(),
                    };
                    counts.set_item(name, updated)?;
                }
            }
            let next_cursor = page.get_item("next_cursor")?;
            if next_cursor.is_none() {
                break;
            }
            cursor = Some(next_cursor);
        }
        let mut any_counts = false;
        for (_, value) in counts.iter() {
            if value.is_truthy()? {
                any_counts = true;
                break;
            }
        }
        let schedule = match task.get_item("schedule").ok() {
            Some(value) if value.is_truthy()? => text(&value)?,
            _ => default_schedule,
        };
        if periodic && !any_counts {
            record_review.call1((owner, schedule))?;
            return Ok((
                true,
                "Nothing to review: no stalled lead, open signal, outbox item or channel fault."
                    .to_owned(),
            ));
        }
        let minute = now_minute.call0()?.extract::<String>()?;
        let task_id = text_or_empty(task.get_item("id").ok())?;
        let command_id = watchdog_review_command_id(owner, &task_id, &minute);
        let kind = if periodic { "review" } else { "re-check" };
        let notice = watchdog_review_notice(kind, task, counts.as_any())?;
        let disposition = wake.call1((notice, command_id))?.extract::<String>()?;
        let (accepted, result) = watchdog_review_outcome(&disposition, counts.as_any())?;
        if periodic {
            record_review.call1((owner, schedule))?;
        }
        Ok((accepted, result))
    }

    #[pyfunction]
    pub fn digest_select_deliveries<'py>(
        py: Python<'py>,
        projects: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let deliveries = PyList::empty(py);
        for entry in projects.try_iter()? {
            let entry = entry?;
            let last_report = match entry.get_item("last_report") {
                Ok(value) => value,
                Err(_) => continue,
            };
            if !last_report.is_truthy()? {
                continue;
            }
            let kind = last_report
                .get_item("kind")
                .ok()
                .and_then(|value| value.extract::<String>().ok());
            let unread = last_report
                .get_item("unread")
                .ok()
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if kind.as_deref() == Some("delivery") && unread {
                let item = PyDict::new(py);
                item.set_item("title", last_report.get_item("title")?)?;
                item.set_item("project", entry.get_item("project_path")?)?;
                deliveries.append(item)?;
            }
        }
        Ok(deliveries)
    }

    #[pyfunction]
    pub fn digest_select_silent<'py>(
        py: Python<'py>,
        projects: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyList>> {
        let silent = PyList::empty(py);
        for entry in projects.try_iter()? {
            let entry = entry?;
            let workers = match entry.get_item("active_workers") {
                Ok(value) => value,
                Err(_) => 0i64.into_pyobject(py)?.into_any(),
            };
            let has_report = entry
                .get_item("last_report")
                .ok()
                .is_some_and(|value| value.is_truthy().unwrap_or(false));
            if workers.gt(0i64)? && !has_report {
                silent.append(digest_project_name(&entry.get_item("project_path")?)?)?;
            }
        }
        Ok(silent)
    }

    fn exception_info<'py>(py: Python<'py>, error: &PyErr) -> PyResult<Bound<'py, PyTuple>> {
        let traceback = match error.traceback(py) {
            Some(traceback) => traceback.into_any(),
            None => py.None().into_bound(py),
        };
        PyTuple::new(
            py,
            [
                error.get_type(py).into_any(),
                error.value(py).clone().into_any(),
                traceback,
            ],
        )
    }

    #[pyfunction]
    pub fn run_digest_task(
        py: Python<'_>,
        _task: &Bound<'_, PyAny>,
        deps: &Bound<'_, PyDict>,
    ) -> PyResult<(bool, String)> {
        let owner_callback = dependency(deps, "owner")?;
        let assemble = dependency(deps, "assemble")?;
        let day_callback = dependency(deps, "day")?;
        let command_chats = dependency(deps, "command_chats")?;
        let enqueue = dependency(deps, "enqueue")?;
        let outbox_state = dependency(deps, "outbox_state")?;
        let enqueue_error_detail = dependency(deps, "enqueue_error_detail")?;
        let log_enqueue_failure = dependency(deps, "log_enqueue_failure")?;
        let global_router = dependency(deps, "global_router")?;
        let router_home = dependency(deps, "router_home")?;
        let publish = dependency(deps, "publish")?;
        let title_for_language = dependency(deps, "title_for_language")?;

        let owner = owner_callback.call0()?.extract::<i64>()?;
        let assembled = assemble.call1((owner,))?;
        let assembled = assembled.cast::<PyTuple>()?;
        let message_text = assembled.get_item(0)?;
        let counts = assembled.get_item(1)?;
        if message_text.is_none() {
            return Ok((true, "Nothing to digest; skipped.".to_owned()));
        }
        let day = day_callback.call0()?.extract::<String>()?;
        let chats = command_chats.call1((owner,))?;
        let mut returned = 0usize;
        let mut failed = 0usize;
        let mut observed: Vec<String> = Vec::new();
        for chat in chats.try_iter()? {
            let chat = chat?;
            let (channel, label, command_chat) = chat.extract::<(String, String, String)>()?;
            let key = format!("digest:{owner}:{day}:{channel}");
            let origin = PyDict::new(py);
            origin.set_item("initiator", "system")?;
            origin.set_item("kind", "digest")?;
            match enqueue.call1((owner, command_chat, &message_text, key, origin, "owner")) {
                Ok(item) => {
                    returned += 1;
                    let state = outbox_state.call1((item,))?.extract::<Option<String>>()?;
                    let display = match state.as_deref() {
                        Some("sent") => "marked sent",
                        Some(
                            "draft" | "queued" | "sending" | "unknown" | "failed" | "discarded",
                        ) => state.as_deref().unwrap(),
                        _ => "status unavailable",
                    };
                    observed.push(format!("{label}={display}"));
                    if matches!(state.as_deref(), Some("failed" | "discarded")) {
                        failed += 1;
                    }
                }
                Err(error) => {
                    log_enqueue_failure.call1((&channel, exception_info(py, &error)?))?;
                    let detail = enqueue_error_detail
                        .call1((error.value(py).clone(),))?
                        .extract::<String>()?;
                    observed.push(format!(
                        "{label}=enqueue failed ({detail}; commit/delivery unknown)"
                    ));
                    failed += 1;
                }
            }
        }
        let details = observed.join(", ");
        if returned > 0 {
            let prefix = if failed > 0 { "FAILED: " } else { "" };
            return Ok((
                true,
                format!(
                    "{prefix}Digest outbox results: {details}; these states do not prove recipient delivery: {}",
                    text(&counts)?
                ),
            ));
        }
        let reason = if failed > 0 {
            format!("FAILED: Digest enqueue results: {details}")
        } else {
            "No available command chat".to_owned()
        };
        let router = global_router.call1((owner,))?;
        let availability = router
            .get_item("availability")
            .ok()
            .and_then(|value| value.extract::<String>().ok());
        if availability.as_deref() != Some("available") {
            return Ok((
                false,
                format!("{reason}; in-app fallback unavailable (Global Router unavailable)."),
            ));
        }
        let home = router_home.call1((owner,))?.extract::<String>()?;
        let scope = PyDict::new(py);
        scope.set_item("owner", owner)?;
        scope.set_item("projectPath", home)?;
        scope.set_item("coordinatorId", router.get_item("conversationId")?)?;
        scope.set_item("bindingRevision", router.get_item("revision")?)?;
        let language = match counts.cast::<PyDict>()?.get_item("language")? {
            Some(value) => value,
            None => py.None().into_bound(py),
        };
        let title = title_for_language.call1((language,))?.extract::<String>()?;
        let payload = PyDict::new(py);
        payload.set_item("kind", "progress")?;
        payload.set_item("title", format!("{title} {day}"))?;
        payload.set_item("message", &message_text)?;
        payload.set_item("idempotency_key", format!("digest:{owner}:{day}"))?;
        publish.call1((scope, payload))?;
        Ok((
            true,
            format!(
                "{reason}; in-app report publish returned: {}",
                text(&counts)?
            ),
        ))
    }

    #[pymodule]
    fn tofu_scheduler(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(cron_matches, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::row_scope, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::encode_grant, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::read_grant, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::attribution, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::creator_fields, module)?)?;
        module.add_function(wrap_pyfunction!(authority_py::owner_paused, module)?)?;
        module.add_function(wrap_pyfunction!(describe_cron, module)?)?;
        module.add_function(wrap_pyfunction!(next_after, module)?)?;
        module.add_function(wrap_pyfunction!(latest_between, module)?)?;
        module.add_function(wrap_pyfunction!(due_slot, module)?)?;
        module.add_function(wrap_pyfunction!(claim_column, module)?)?;
        module.add_function(wrap_pyfunction!(task_owner_user_id, module)?)?;
        module.add_function(wrap_pyfunction!(require_agent_command, module)?)?;
        module.add_function(wrap_pyfunction!(require_code_exec_allowed, module)?)?;
        module.add_function(wrap_pyfunction!(require_schedulable_type_change, module)?)?;
        module.add_function(wrap_pyfunction!(validate_cron_schedule, module)?)?;
        module.add_function(wrap_pyfunction!(run_claimed_kind, module)?)?;
        module.add_function(wrap_pyfunction!(thread_name, module)?)?;
        module.add_function(wrap_pyfunction!(run_result_request, module)?)?;
        module.add_function(wrap_pyfunction!(execution_log_entry, module)?)?;
        module.add_function(wrap_pyfunction!(run_and_record, module)?)?;
        module.add_function(wrap_pyfunction!(reconcile_and_decide, module)?)?;
        module.add_function(wrap_pyfunction!(poll_append_request, module)?)?;
        module.add_function(wrap_pyfunction!(proactive_turn_request, module)?)?;
        module.add_function(wrap_pyfunction!(run_code_task, module)?)?;
        module.add_function(wrap_pyfunction!(run_proactive_turn, module)?)?;
        module.add_function(wrap_pyfunction!(run_prompt_task, module)?)?;
        module.add_function(wrap_pyfunction!(format_storage_backup, module)?)?;
        module.add_function(wrap_pyfunction!(format_storage_reclaim, module)?)?;
        module.add_function(wrap_pyfunction!(format_reserve_reclaim, module)?)?;
        module.add_function(wrap_pyfunction!(daily_report_result, module)?)?;
        module.add_function(wrap_pyfunction!(sorted_json_result, module)?)?;
        module.add_function(wrap_pyfunction!(dispatch_service_task, module)?)?;
        module.add_function(wrap_pyfunction!(project_wake_notice, module)?)?;
        module.add_function(wrap_pyfunction!(wake_notice_subject, module)?)?;
        module.add_function(wrap_pyfunction!(project_wake_command_id, module)?)?;
        module.add_function(wrap_pyfunction!(project_wake_premise, module)?)?;
        module.add_function(wrap_pyfunction!(project_wake_outcome, module)?)?;
        module.add_function(wrap_pyfunction!(run_project_wake_task, module)?)?;
        module.add_function(wrap_pyfunction!(run_scheduled_review_task, module)?)?;
        module.add_function(wrap_pyfunction!(digest_select_deliveries, module)?)?;
        module.add_function(wrap_pyfunction!(digest_select_silent, module)?)?;
        module.add_function(wrap_pyfunction!(run_digest_task, module)?)?;
        module.add_function(wrap_pyfunction!(watchdog_review_notice, module)?)?;
        module.add_function(wrap_pyfunction!(watchdog_review_command_id, module)?)?;
        module.add_function(wrap_pyfunction!(watchdog_review_outcome, module)?)?;
        module.add_function(wrap_pyfunction!(digest_project_name, module)?)?;
        module.add_function(wrap_pyfunction!(digest_stamp, module)?)?;
        module.add_function(wrap_pyfunction!(poll_update_fields, module)?)?;
        module.add_function(wrap_pyfunction!(execution_update_fields, module)?)?;
        module.add_function(wrap_pyfunction!(derive_condition_kind, module)?)?;
        module.add_function(wrap_pyfunction!(derive_scheduled_condition_kind, module)?)?;
        module.add_function(wrap_pyfunction!(claim_request, module)?)?;
        module.add_function(wrap_pyfunction!(claim_outcome, module)?)?;
        module.add_function(wrap_pyfunction!(startup_queue, module)?)?;
        module.add_function(wrap_pyfunction!(startup_snapshot, module)?)?;
        module.add_function(wrap_pyfunction!(startup_complete, module)?)?;
        module.add_class::<PendingReruns>()?;
        module.add_class::<ThreadRegistry>()?;
        module.add_function(wrap_pyfunction!(run_single_flight, module)?)?;
        Ok(())
    }
}
