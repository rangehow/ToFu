//! The PyO3 boundary the application's Python storage client drives.
//!
//! `lib/storage/v2_client.py` is the thin facade: it keeps the Python-side
//! owners (credential redaction, committed-event publication, readiness
//! formatting, the asyncio guard) and delegates transport, pool, replay,
//! deadlines, commit watches and checkpoint control to this crate. The
//! extension exposes three things:
//!
//! - [`PyStorageV2Client`]: the client, one per Python `StorageV2Client`;
//! - [`PyCancellation`]: the token a caller's cancellation object binds to;
//! - [`StorageClientError`]: the classified failure, carrying the same fields
//!   as `lib.storage.errors.StorageError`.
//!
//! Callbacks are deliberately narrow. `set_observer` receives the Python
//! owner of metrics/logging/committed-event publication; `bind_runtime_recovery`
//! receives the supervisor's liveness resolver. Both are called from the
//! calling thread so the Python boundary keeps its process-local state. The
//! only remaining transport split is the connector: [`PySessionConnector`]
//! drives the supervisor-owned embedded engine through one adapter object,
//! while the default connector owns loopback framed sessions.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyTuple};
use serde_json::{Map, Number, Value};

use crate::cancel::Cancellation;
use crate::checkpoint::now_seconds;
use crate::client::{
    validate_config, ClientConfig, RetryNotice, RuntimeRecovery, SessionConnector, StorageObserver,
    StorageV2Client,
};
use crate::error::StorageError as ClientError;
use crate::session::{SessionTransport, TransportError, TransportResult, WireResponse};

create_exception!(
    tofu_storage_client,
    StorageClientError,
    PyException,
    "Classified storage.v2 failure (`lib.storage.errors.StorageError`)."
);

/// The Python-side attributes `StorageError` carries.
fn classified_error(py: Python<'_>, error: ClientError) -> PyErr {
    let exception = StorageClientError::new_err(error.message.clone());
    let value = exception.value(py);
    let _ = value.setattr("code", error.code.clone());
    let _ = value.setattr("message", error.message.clone());
    let _ = value.setattr("retryable", error.retryable);
    let _ = value.setattr("retry_after_ms", error.retry_after_ms);
    let _ = value.setattr("operation_id", error.operation_id.clone());
    let _ = value.setattr("request_not_dispatched", error.request_not_dispatched);
    let _ = value.setattr("wire_code", error.wire_code.clone());
    exception
}

fn classified_error_object<'py>(
    py: Python<'py>,
    error: ClientError,
) -> PyResult<Bound<'py, PyAny>> {
    let exception = classified_error(py, error);
    Ok(exception.value(py).clone().into_any())
}

/// Python value -> JSON value (`serde_json` is the wire codec).
fn py_to_value(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    if value.is_none() {
        return Ok(Value::Null);
    }
    if value.is_instance_of::<PyBool>() {
        return value.extract::<bool>().map(Value::Bool);
    }
    if let Ok(integer) = value.extract::<i64>() {
        return Ok(Value::Number(Number::from(integer)));
    }
    if let Ok(integer) = value.extract::<u64>() {
        return Ok(Value::Number(Number::from(integer)));
    }
    if let Ok(float) = value.extract::<f64>() {
        return Number::from_f64(float)
            .map(Value::Number)
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("non-finite storage number"));
    }
    if let Ok(text) = value.extract::<String>() {
        return Ok(Value::String(text));
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        let mut map = Map::new();
        for (key, item) in dict.iter() {
            map.insert(key.extract::<String>()?, py_to_value(&item)?);
        }
        return Ok(Value::Object(map));
    }
    if let Ok(list) = value.cast::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            items.push(py_to_value(&item)?);
        }
        return Ok(Value::Array(items));
    }
    if let Ok(tuple) = value.cast::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            items.push(py_to_value(&item)?);
        }
        return Ok(Value::Array(items));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "storage.v2 payload must be JSON-compatible",
    ))
}

fn py_to_map(value: Option<&Py<PyAny>>, py: Python<'_>) -> PyResult<Option<Map<String, Value>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    match py_to_value(value.bind(py))? {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(map)),
        _ => Err(pyo3::exceptions::PyTypeError::new_err(
            "storage.v2 payload must be an object",
        )),
    }
}

fn value_to_py<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_bound(py),
        Value::Bool(flag) => (*flag).into_pyobject(py)?.to_owned().into_any(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.into_pyobject(py)?.into_any()
            } else if let Some(integer) = number.as_u64() {
                integer.into_pyobject(py)?.into_any()
            } else {
                number
                    .as_f64()
                    .unwrap_or_default()
                    .into_pyobject(py)?
                    .into_any()
            }
        }
        Value::String(text) => text.into_pyobject(py)?.into_any(),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(value_to_py(py, item)?)?;
            }
            list.into_any()
        }
        Value::Object(map) => {
            let dict = PyDict::new(py);
            for (key, item) in map {
                dict.set_item(key, value_to_py(py, item)?)?;
            }
            dict.into_any()
        }
    })
}

fn map_to_py<'py>(py: Python<'py>, map: &Map<String, Value>) -> PyResult<Bound<'py, PyAny>> {
    value_to_py(py, &Value::Object(map.clone()))
}

fn dict_to_response(dict: &Bound<'_, PyDict>) -> PyResult<WireResponse> {
    let status = dict
        .get_item("status")?
        .and_then(|status| status.extract::<i64>().ok())
        .unwrap_or(0);
    let payload = match dict.get_item("payload")? {
        Some(payload) => py_to_value(&payload)?,
        None => Value::Null,
    };
    Ok(WireResponse {
        status: u16::try_from(status.max(0)).unwrap_or(1),
        payload: Vec::new(),
        error_code: dict
            .get_item("error_code")?
            .and_then(|code| code.extract::<String>().ok())
            .filter(|code| !code.is_empty()),
        error_message: dict
            .get_item("error_message")?
            .and_then(|message| message.extract::<String>().ok())
            .filter(|message| !message.is_empty()),
        retryable: dict
            .get_item("retryable")?
            .is_some_and(|flag| flag.is_truthy().unwrap_or(false)),
        payload_value: Some(payload),
    })
}

/// One in-process session: a Python adapter owns the engine handle.
struct PySession {
    adapter: Py<PyAny>,
}

impl SessionTransport for PySession {
    fn set_timeout(&mut self, timeout: Duration) -> TransportResult<()> {
        Python::attach(|py| {
            let _ = self
                .adapter
                .call_method1(py, "set_timeout", (timeout.as_secs_f64(),));
            Ok(())
        })
    }

    fn request(
        &mut self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        Python::attach(|py| {
            let body = map_to_py(py, payload).map_err(|_| TransportError::Io)?;
            let response = self
                .adapter
                .call_method1(
                    py,
                    "request",
                    (operation, body, command_id, deadline_unix_ms),
                )
                .map_err(|_| TransportError::Io)?;
            let dict = response
                .bind(py)
                .cast::<PyDict>()
                .map_err(|_| {
                    TransportError::Protocol("adapter response is not a mapping".to_owned())
                })?
                .clone();
            dict_to_response(&dict).map_err(|_| TransportError::Io)
        })
    }

    fn request_many(
        &mut self,
        requests: &[(String, Map<String, Value>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        Python::attach(|py| {
            let list = PyList::empty(py);
            for (operation, payload) in requests {
                let body = map_to_py(py, payload).map_err(|_| TransportError::Io)?;
                list.append((operation, body))
                    .map_err(|_| TransportError::Io)?;
            }
            let response =
                match self
                    .adapter
                    .call_method1(py, "request_many", (list, deadline_unix_ms))
                {
                    Ok(response) => response,
                    Err(_) => return Err(TransportError::Io),
                };
            let items = response
                .bind(py)
                .cast::<PyList>()
                .map_err(|_| {
                    TransportError::Protocol("adapter request_many is not a list".to_owned())
                })?
                .clone();
            let mut answers = Vec::with_capacity(items.len());
            for item in items.iter() {
                if item.is_none() {
                    answers.push(None);
                    continue;
                }
                let dict = item.cast::<PyDict>().map_err(|_| {
                    TransportError::Protocol("adapter answer is not a mapping".to_owned())
                })?;
                answers.push(Some(
                    dict_to_response(dict).map_err(|_| TransportError::Io)?,
                ));
            }
            Ok(answers)
        })
    }

    fn interrupt_handle(&mut self) -> Option<std::net::TcpStream> {
        // An in-process execute has no socket to shut down; the caller's
        // cancellation is still honoured between attempts.
        None
    }

    fn probe_liveness(&mut self) -> bool {
        Python::attach(|py| {
            self.adapter
                .call_method0(py, "probe_liveness")
                .ok()
                .and_then(|value| value.bind(py).is_truthy().ok())
                .unwrap_or(false)
        })
    }

    fn close(&mut self) {
        Python::attach(|py| {
            let _ = self.adapter.call_method0(py, "close");
        });
    }
}

struct PySessionConnector {
    adapter: Py<PyAny>,
}

impl SessionConnector for PySessionConnector {
    fn open(
        &self,
        _timeout: Duration,
        _cancellation: Option<&Cancellation>,
    ) -> TransportResult<Box<dyn SessionTransport>> {
        Python::attach(|py| {
            Ok(Box::new(PySession {
                adapter: self.adapter.clone_ref(py),
            }) as Box<dyn SessionTransport>)
        })
    }
}

/// The Python owner of metrics, retry logging and committed-event publication.
struct PythonObserver {
    target: Py<PyAny>,
    /// The first failure raised by a post-commit publication. The RPC already
    /// committed, so the wrapper re-raises it after the call returns instead
    /// of pretending the command failed. Observability failures (`rpc`,
    /// `retry`, `slow_wait`) are never stored: they must not break the RPC.
    publication_error: Mutex<Option<PyErr>>,
}

impl PythonObserver {
    fn new(target: Py<PyAny>) -> Self {
        Self {
            target,
            publication_error: Mutex::new(None),
        }
    }

    fn record(&self, error: PyErr) {
        let mut slot = self
            .publication_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if slot.is_none() {
            *slot = Some(error);
        }
    }

    fn take(&self) -> Option<PyErr> {
        self.publication_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }

    fn call<'py>(&self, py: Python<'py>, method: &str, args: impl pyo3::call::PyCallArgs<'py>) {
        if let Err(error) = self.target.call_method1(py, method, args) {
            let _ = error;
        }
    }
}

impl StorageObserver for PythonObserver {
    fn rpc(
        &self,
        kind: &str,
        operation: &str,
        elapsed: Duration,
        outcome: &str,
        code: &str,
        command_id: Option<&str>,
        attempts: u32,
    ) {
        Python::attach(|py| {
            self.call(
                py,
                "rpc",
                (
                    kind,
                    operation,
                    elapsed.as_secs_f64(),
                    outcome,
                    code,
                    command_id,
                    attempts,
                ),
            );
        });
    }

    fn retry(&self, notice: &RetryNotice<'_>) {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            let _ = dict.set_item("kind", notice.kind);
            let _ = dict.set_item("operation", notice.operation);
            let _ = dict.set_item("next_attempt", notice.next_attempt);
            let _ = dict.set_item("attempt_cap", notice.attempt_cap);
            let _ = dict.set_item("pause", notice.pause.as_secs_f64());
            let _ = dict.set_item("waited", notice.waited.as_secs_f64());
            if let Ok(error) = classified_error_object(py, notice.error.clone()) {
                let _ = dict.set_item("error", error);
            }
            self.call(py, "retry", (dict,));
        });
    }

    fn slow_wait(&self, error: &ClientError) {
        Python::attach(|py| {
            if let Ok(error) = classified_error_object(py, error.clone()) {
                self.call(py, "slow_wait", (error,));
            }
        });
    }

    fn committed_events(&self, events: &[Value]) {
        Python::attach(|py| {
            let list = PyList::empty(py);
            for event in events {
                if let Ok(value) = value_to_py(py, event) {
                    let _ = list.append(value);
                }
            }
            if let Err(error) = self.target.call_method1(py, "committed_events", (list,)) {
                self.record(error);
            }
        });
    }

    fn committed_operation(&self, operation: &str) {
        Python::attach(|py| {
            if let Err(error) = self
                .target
                .call_method1(py, "committed_operation", (operation,))
            {
                self.record(error);
            }
        });
    }
}

/// The supervisor's liveness resolver, called between replay attempts.
struct PythonRecovery {
    resolve: Py<PyAny>,
}

impl RuntimeRecovery for PythonRecovery {
    fn resolve(&self, pause: Duration) -> Result<Arc<StorageV2Client>, ClientError> {
        Python::attach(|py| {
            let candidate = self
                .resolve
                .call1(py, (pause.as_secs_f64(),))
                .map_err(|_| {
                    ClientError::new("database_unavailable", "storage recovery aborted")
                })?;
            candidate
                .bind(py)
                .extract::<PyRef<'_, PyStorageV2Client>>()
                .map(|candidate| candidate.inner.clone())
                .map_err(|_| {
                    ClientError::new(
                        "database_integrity",
                        "storage recovery returned an unexpected client",
                    )
                })
        })
    }
}

/// Cooperative cancellation of one call.
#[pyclass(name = "Cancellation", module = "tofu_storage_client", frozen)]
pub struct PyCancellation {
    inner: Arc<Cancellation>,
}

#[pymethods]
impl PyCancellation {
    #[new]
    fn new() -> Self {
        Self {
            inner: Arc::new(Cancellation::new()),
        }
    }

    fn cancel(&self) {
        self.inner.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// The storage.v2 client.
#[pyclass(name = "StorageV2Client", module = "tofu_storage_client", frozen)]
pub struct PyStorageV2Client {
    inner: Arc<StorageV2Client>,
    observer_state: Mutex<Option<Arc<PythonObserver>>>,
}

#[allow(clippy::too_many_arguments)]
fn build_config(
    py: Python<'_>,
    host: String,
    port: u16,
    secret: &[u8],
    owner_id: u64,
    tenant_id: Option<u64>,
    timeout: f64,
    read_attempts: u32,
    session_pool_size: Option<usize>,
) -> PyResult<ClientConfig> {
    let mut config = ClientConfig::new(&host, port, secret, owner_id, tenant_id);
    config.timeout = Duration::from_secs_f64(timeout.max(0.0));
    config.read_attempts = read_attempts.max(1);
    config.session_pool_size = session_pool_size;
    validate_config(&config).map_err(|error| classified_error(py, error))?;
    Ok(config)
}

fn client_from_config(
    py: Python<'_>,
    config: ClientConfig,
    connector: Option<Arc<dyn SessionConnector>>,
) -> PyResult<PyStorageV2Client> {
    let inner = match connector {
        Some(connector) => StorageV2Client::with_connector(config, connector),
        None => StorageV2Client::new(config).map_err(|error| classified_error(py, error))?,
    };
    Ok(PyStorageV2Client {
        inner: Arc::new(inner),
        observer_state: Mutex::new(None),
    })
}

fn cancellation_arc(
    py: Python<'_>,
    cancellation: Option<Py<PyCancellation>>,
) -> PyResult<Option<Arc<Cancellation>>> {
    match cancellation {
        Some(token) => Ok(Some(token.borrow(py).inner.clone())),
        None => Ok(None),
    }
}

#[pymethods]
impl PyStorageV2Client {
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (host, port, secret, *, owner_id, tenant_id, timeout=5.0, read_attempts=3, session_pool_size=None))]
    fn new(
        py: Python<'_>,
        host: String,
        port: u16,
        secret: &[u8],
        owner_id: u64,
        tenant_id: Option<u64>,
        timeout: f64,
        read_attempts: u32,
        session_pool_size: Option<usize>,
    ) -> PyResult<Self> {
        let config = build_config(
            py,
            host,
            port,
            secret,
            owner_id,
            tenant_id,
            timeout,
            read_attempts,
            session_pool_size,
        )?;
        client_from_config(py, config, None)
    }

    /// A client whose sessions execute through a Python adapter.
    ///
    /// The adapter is the supervisor-owned embedded engine: `request`,
    /// `request_many`, `probe_liveness`, `set_timeout` and `close` are the
    /// only members the client uses. Authentication and engine lifetime stay
    /// with the adapter's owner; this constructor only replaces session
    /// creation.
    #[classmethod]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (host, port, secret, adapter, *, owner_id, tenant_id, timeout=5.0, read_attempts=3, session_pool_size=None))]
    fn with_python_transport(
        _cls: &Bound<'_, pyo3::types::PyType>,
        py: Python<'_>,
        host: String,
        port: u16,
        secret: &[u8],
        adapter: Py<PyAny>,
        owner_id: u64,
        tenant_id: Option<u64>,
        timeout: f64,
        read_attempts: u32,
        session_pool_size: Option<usize>,
    ) -> PyResult<Self> {
        let config = build_config(
            py,
            host,
            port,
            secret,
            owner_id,
            tenant_id,
            timeout,
            read_attempts,
            session_pool_size,
        )?;
        client_from_config(py, config, Some(Arc::new(PySessionConnector { adapter })))
    }

    fn set_observer(&self, observer: Py<PyAny>) {
        let state = Arc::new(PythonObserver::new(observer));
        self.inner.set_observer(state.clone());
        *self
            .observer_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(state);
    }

    fn bind_runtime_recovery(&self, resolve: Py<PyAny>) {
        self.inner
            .bind_runtime_recovery(Arc::new(PythonRecovery { resolve }));
    }

    /// Re-raise a post-commit publication failure the observer captured.
    fn raise_observer_error(&self) -> PyResult<()> {
        let state = self
            .observer_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        match state.and_then(|state| state.take()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[getter]
    fn request_timeout_seconds(&self) -> f64 {
        self.inner.request_timeout().as_secs_f64()
    }

    #[getter]
    fn endpoint(&self) -> (String, u16) {
        let (host, port) = self.inner.endpoint();
        (host.to_owned(), port)
    }

    fn close(&self) {
        self.inner.close();
    }

    fn resource_snapshot(&self) -> PyResult<Py<PyAny>> {
        Python::attach(|py| {
            let (snapshot, ceiling) = self.inner.resource_snapshot();
            let dict = PyDict::new(py);
            dict.set_item("capacity", snapshot.capacity)?;
            dict.set_item("used", snapshot.used)?;
            dict.set_item("idle", snapshot.idle)?;
            dict.set_item("retiring", snapshot.retiring)?;
            dict.set_item("completed", snapshot.completed)?;
            dict.set_item("ceiling", ceiling)?;
            Ok(dict.into_any().unbind())
        })
    }

    fn resize_resource_capacity(&self, capacity: usize) -> PyResult<()> {
        self.inner
            .resize_resource_capacity(capacity)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    fn set_readiness_budget(&self, budget: Option<Py<PyAny>>) -> PyResult<()> {
        Python::attach(|py| {
            let map = match budget {
                Some(budget) => match py_to_value(budget.bind(py))? {
                    Value::Null => None,
                    Value::Object(map) => Some(map),
                    _ => {
                        return Err(pyo3::exceptions::PyTypeError::new_err(
                            "storage readiness budget must be a mapping",
                        ))
                    }
                },
                None => None,
            };
            self.inner.set_readiness_budget(map);
            Ok(())
        })
    }

    fn readiness_budget(&self) -> PyResult<Py<PyAny>> {
        Python::attach(|py| Ok(map_to_py(py, &self.inner.readiness_budget())?.unbind()))
    }

    #[pyo3(signature = (operation, payload=None, deadline=None, cancellation=None, wait_for_authority=true))]
    fn query(
        &self,
        py: Python<'_>,
        operation: String,
        payload: Option<Py<PyAny>>,
        deadline: Option<f64>,
        cancellation: Option<Py<PyCancellation>>,
        wait_for_authority: bool,
    ) -> PyResult<Py<PyAny>> {
        let payload = py_to_map(payload.as_ref(), py)?;
        let cancellation = cancellation_arc(py, cancellation)?;
        let deadline = deadline.map(Duration::from_secs_f64);
        let result = py.detach(|| {
            self.inner.query_with_wait(
                &operation,
                payload.as_ref(),
                deadline,
                cancellation.as_deref(),
                wait_for_authority,
            )
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (requests, deadline=None, wait_for_authority=true))]
    fn query_many(
        &self,
        py: Python<'_>,
        requests: Vec<(String, Option<Py<PyAny>>)>,
        deadline: Option<f64>,
        wait_for_authority: bool,
    ) -> PyResult<Py<PyAny>> {
        let mut converted = Vec::with_capacity(requests.len());
        for (operation, payload) in requests {
            converted.push((operation, py_to_map(payload.as_ref(), py)?));
        }
        let deadline = deadline.map(Duration::from_secs_f64);
        let outcomes = py.detach(|| {
            self.inner
                .query_many_with_wait(&converted, deadline, wait_for_authority)
        });
        let list = PyList::empty(py);
        for outcome in outcomes {
            match outcome {
                Ok(value) => list.append(value_to_py(py, &value)?)?,
                Err(error) => list.append(classified_error_object(py, error)?)?,
            }
        }
        Ok(list.into_any().unbind())
    }

    #[pyo3(signature = (operation, payload, command_id=None, priority="user", deadline=None, wait_for_authority=true))]
    #[allow(clippy::too_many_arguments)]
    fn command(
        &self,
        py: Python<'_>,
        operation: String,
        payload: Option<Py<PyAny>>,
        command_id: Option<String>,
        priority: &str,
        deadline: Option<f64>,
        wait_for_authority: bool,
    ) -> PyResult<Py<PyAny>> {
        let _ = priority;
        let payload = py_to_map(payload.as_ref(), py)?;
        let deadline = deadline.map(Duration::from_secs_f64);
        let result = py.detach(|| {
            self.inner.command_pre_redacted_with_wait(
                &operation,
                payload.as_ref(),
                command_id.as_deref(),
                deadline,
                wait_for_authority,
            )
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (deadline=None))]
    fn health(&self, py: Python<'_>, deadline: Option<f64>) -> PyResult<Py<PyAny>> {
        let deadline = deadline.map(Duration::from_secs_f64);
        let value = py.detach(|| self.inner.health(deadline));
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (deadline=None))]
    fn metrics(&self, py: Python<'_>, deadline: Option<f64>) -> PyResult<Py<PyAny>> {
        let deadline = deadline.map(Duration::from_secs_f64);
        let value = py.detach(|| self.inner.metrics(deadline));
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (operation, payload=None, deadline=None))]
    fn maintenance(
        &self,
        py: Python<'_>,
        operation: String,
        payload: Option<Py<PyAny>>,
        deadline: Option<f64>,
    ) -> PyResult<Py<PyAny>> {
        let payload = py_to_map(payload.as_ref(), py)?;
        let deadline = deadline.map(Duration::from_secs_f64);
        let result = py.detach(|| {
            self.inner
                .maintenance(&operation, payload.as_ref(), deadline)
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (cursor, deadline_unix_ms, cancellation=None))]
    fn worker_watch(
        &self,
        py: Python<'_>,
        cursor: Py<PyAny>,
        deadline_unix_ms: u64,
        cancellation: Option<Py<PyCancellation>>,
    ) -> PyResult<Py<PyAny>> {
        let cursor = py_to_value(cursor.bind(py))?;
        let cancellation = cancellation_arc(py, cancellation)?;
        let result = py.detach(|| {
            self.inner
                .worker_watch(cursor, deadline_unix_ms, cancellation.as_deref())
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    #[pyo3(signature = (cursor, deadline_unix_ms, cancellation=None))]
    fn conversation_watch(
        &self,
        py: Python<'_>,
        cursor: Py<PyAny>,
        deadline_unix_ms: u64,
        cancellation: Option<Py<PyCancellation>>,
    ) -> PyResult<Py<PyAny>> {
        let cursor = py_to_value(cursor.bind(py))?;
        let cancellation = cancellation_arc(py, cancellation)?;
        let result = py.detach(|| {
            self.inner
                .conversation_watch(cursor, deadline_unix_ms, cancellation.as_deref())
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    fn native_checkpoint_available(&self, py: Python<'_>, user_id: u64) -> PyResult<bool> {
        // The checkpoint port performs a socket round trip; release the GIL
        // so Python proxy/relay threads and observers keep running (a held
        // GIL made a loopback relay reset the capability probe).
        let result = py.detach(|| self.inner.native_checkpoint_available(user_id));
        result.map_err(|error| classified_error(py, error))
    }

    #[pyo3(signature = (operation, payload, *, user_id, deadline_unix_ms, response_bytes))]
    fn native_checkpoint_control(
        &self,
        py: Python<'_>,
        operation: String,
        payload: Py<PyAny>,
        user_id: u64,
        deadline_unix_ms: u64,
        response_bytes: u64,
    ) -> PyResult<Py<PyAny>> {
        let payload = match py_to_value(payload.bind(py))? {
            Value::Object(map) => map,
            _ => {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "native checkpoint payload must be an object",
                ))
            }
        };
        let result = py.detach(|| {
            self.inner.native_checkpoint_control(
                &operation,
                payload,
                user_id,
                deadline_unix_ms,
                response_bytes,
            )
        });
        let value = result.map_err(|error| classified_error(py, error))?;
        Ok(value_to_py(py, &value)?.unbind())
    }

    /// The current time in the client's unix-ms clock unit.
    fn now_unix_ms(&self) -> u64 {
        (now_seconds() * 1000.0) as u64
    }
}

#[pymodule]
fn tofu_storage_client(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyStorageV2Client>()?;
    module.add_class::<PyCancellation>()?;
    module.add(
        "StorageClientError",
        module.py().get_type::<StorageClientError>(),
    )?;
    // The retry-budget guardrail is a Rust-owned contract constant; the
    // Python policy parity test reads it here instead of restating it.
    module.add(
        "LIVE_AUTHORITY_RETRY_BUDGET_SECONDS",
        crate::policy::LIVE_AUTHORITY_RETRY_BUDGET_SECONDS,
    )?;
    Ok(())
}
