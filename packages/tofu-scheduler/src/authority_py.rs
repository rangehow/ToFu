//! PyO3 bindings for the pure scheduler row/grant helpers in
//! `lib/scheduler/authority.py`.
//!
//! The constants with another Python owner (the task-type sets from
//! `lib.scheduler.tool_defs`, plus the creator-grant key, the grant version and
//! the creator roles from `lib.scheduler.authority`) are arguments on every
//! call, so this layer never becomes a second authority for them. `json.loads`
//! stays Python's parser on purpose: the oracle accepts its lenient forms
//! (`NaN`, duplicate keys, arbitrary-size integers, bytes input), and a
//! stricter Rust parser would answer `None` where the oracle reads a grant.

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

use crate::authority::{encode, JsonNode};

fn none<'py>(py: Python<'py>) -> Bound<'py, PyAny> {
    py.None().into_bound(py)
}

fn get_or_none<'py>(value: &Bound<'py, PyAny>, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
    let dict = value.cast::<PyDict>();
    if let Ok(dict) = dict {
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

fn item_or_none<'py>(dict: &Bound<'py, PyDict>, key: &str) -> PyResult<Bound<'py, PyAny>> {
    Ok(dict.get_item(key)?.unwrap_or_else(|| none(dict.py())))
}

fn tools_config<'py>(row: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyDict>>> {
    let Some(config) = get_or_none(row, "tools_config")? else {
        return Ok(None);
    };
    let py = row.py();
    if config.is_instance_of::<PyString>() {
        let source = if config.is_truthy()? {
            config
        } else {
            PyString::new(py, "{}").into_any()
        };
        let loaded = match py.import("json")?.getattr("loads")?.call1((source,)) {
            Ok(value) => value,
            Err(error) if error.is_instance_of::<PyValueError>(py) => return Ok(None),
            Err(error) => return Err(error),
        };
        return Ok(loaded.cast::<PyDict>().ok().cloned());
    }
    Ok(config.cast::<PyDict>().ok().cloned())
}

fn valid_grant(
    grant: &Bound<'_, PyAny>,
    grant_version: &Bound<'_, PyAny>,
    creator_roles: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    let Ok(dict) = grant.cast::<PyDict>() else {
        return Ok(false);
    };
    let Some(creator) = dict.get_item("creator")? else {
        return Ok(false);
    };
    let Ok(creator) = creator.cast::<PyDict>() else {
        return Ok(false);
    };
    if !item_or_none(dict, "version")?.eq(grant_version)? {
        return Ok(false);
    }
    if !item_or_none(dict, "scope")?.eq("project")? {
        return Ok(false);
    }
    let role = item_or_none(creator, "role")?;
    if !creator_roles.contains(&role)? {
        return Ok(false);
    }
    for key in ["projectPath", "coordinatorId"] {
        let value = item_or_none(dict, key)?;
        if !value.is_instance_of::<PyString>() || !value.is_truthy()? {
            return Ok(false);
        }
    }
    if !item_or_none(dict, "reason")?.is_instance_of::<PyString>() {
        return Ok(false);
    }
    if role.eq("worker")? {
        let assigned = match creator.get_item("assignmentId")? {
            Some(value) => value.is_truthy()?,
            None => false,
        };
        if !assigned {
            return Ok(false);
        }
    }
    Ok(true)
}

fn grant_from_row<'py>(
    row: &Bound<'py, PyAny>,
    project_wake_type: &str,
    role_create_task_types: &Bound<'py, PyAny>,
    creator_grant_key: &str,
    grant_version: &Bound<'py, PyAny>,
    creator_roles: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = row.py();
    let task_type = get_or_none(row, "task_type")?.unwrap_or_else(|| none(py));
    let grant = if task_type.eq(project_wake_type)? {
        let command = get_or_none(row, "command")?.unwrap_or_else(|| none(py));
        let source = if command.is_truthy()? {
            command
        } else {
            PyString::new(py, "").into_any()
        };
        match py.import("json")?.getattr("loads")?.call1((source,)) {
            Ok(value) => value,
            Err(error)
                if error.is_instance_of::<PyValueError>(py)
                    || error.is_instance_of::<PyTypeError>(py) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
    } else if role_create_task_types.contains(&task_type)? {
        let Some(config) = tools_config(row)? else {
            return Ok(None);
        };
        let Some(value) = config.get_item(creator_grant_key)? else {
            return Ok(None);
        };
        value
    } else {
        return Ok(None);
    };
    if !valid_grant(&grant, grant_version, creator_roles)? {
        return Ok(None);
    }
    Ok(Some(grant))
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
pub fn row_scope(
    row: &Bound<'_, PyAny>,
    project_wake_type: &str,
    service_task_types: &Bound<'_, PyAny>,
    schedulable_task_types: &Bound<'_, PyAny>,
    role_create_task_types: &Bound<'_, PyAny>,
    creator_grant_key: &str,
    grant_version: &Bound<'_, PyAny>,
    creator_roles: &Bound<'_, PyAny>,
) -> PyResult<&'static str> {
    let task_type = get_or_none(row, "task_type")?.unwrap_or_else(|| none(row.py()));
    if task_type.eq(project_wake_type)? {
        return Ok("project");
    }
    if service_task_types.contains(&task_type)? {
        return Ok("service");
    }
    if schedulable_task_types.contains(&task_type)? {
        let grant = grant_from_row(
            row,
            project_wake_type,
            role_create_task_types,
            creator_grant_key,
            grant_version,
            creator_roles,
        )?;
        return Ok(if grant.is_some() { "project" } else { "owner" });
    }
    Ok("system")
}

#[pyfunction]
pub fn read_grant<'py>(
    row: &Bound<'py, PyAny>,
    project_wake_type: &str,
    role_create_task_types: &Bound<'py, PyAny>,
    creator_grant_key: &str,
    grant_version: &Bound<'py, PyAny>,
    creator_roles: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    grant_from_row(
        row,
        project_wake_type,
        role_create_task_types,
        creator_grant_key,
        grant_version,
        creator_roles,
    )
}

#[pyfunction]
pub fn attribution<'py>(
    row: &Bound<'py, PyAny>,
    project_wake_type: &str,
    role_create_task_types: &Bound<'py, PyAny>,
    creator_grant_key: &str,
    grant_version: &Bound<'py, PyAny>,
    creator_roles: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let py = row.py();
    let Some(grant) = grant_from_row(
        row,
        project_wake_type,
        role_create_task_types,
        creator_grant_key,
        grant_version,
        creator_roles,
    )?
    else {
        return Ok(None);
    };
    let Ok(dict) = grant.cast::<PyDict>() else {
        return Ok(None);
    };
    let Some(creator) = dict.get_item("creator")? else {
        return Ok(None);
    };
    let Ok(creator) = creator.cast::<PyDict>() else {
        return Ok(None);
    };
    let created_by = PyDict::new(py);
    for key in [
        "role",
        "conversationId",
        "turnId",
        "attemptId",
        "assignmentId",
        "requestAttemptId",
    ] {
        created_by.set_item(key, item_or_none(creator, key)?)?;
    }
    created_by.set_item("projectPath", item_or_none(dict, "projectPath")?)?;
    created_by.set_item("leadConversationId", item_or_none(dict, "coordinatorId")?)?;
    let described = PyDict::new(py);
    described.set_item("created_by", created_by)?;
    described.set_item("purpose", item_or_none(dict, "reason")?)?;
    Ok(Some(described))
}

#[pyfunction]
pub fn creator_fields<'py>(
    row: &Bound<'py, PyAny>,
    project_wake_type: &str,
    role_create_task_types: &Bound<'py, PyAny>,
    creator_grant_key: &str,
    grant_version: &Bound<'py, PyAny>,
    creator_roles: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = row.py();
    let fields = PyDict::new(py);
    if row.is_none() {
        return Ok(fields);
    }
    let Some(described) = attribution(
        row,
        project_wake_type,
        role_create_task_types,
        creator_grant_key,
        grant_version,
        creator_roles,
    )?
    else {
        return Ok(fields);
    };
    let Some(created_by) = described.get_item("created_by")? else {
        return Ok(fields);
    };
    let Ok(created_by) = created_by.cast::<PyDict>() else {
        return Ok(fields);
    };
    let assignment = item_or_none(created_by, "assignmentId")?;
    let assignment = if assignment.is_truthy()? {
        assignment
    } else {
        PyString::new(py, "").into_any()
    };
    fields.set_item("created_by_role", item_or_none(created_by, "role")?)?;
    fields.set_item(
        "created_by_conversation",
        item_or_none(created_by, "conversationId")?,
    )?;
    fields.set_item("created_by_assignment", assignment)?;
    fields.set_item("purpose", item_or_none(&described, "purpose")?)?;
    Ok(fields)
}

#[pyfunction]
pub fn owner_paused(row: &Bound<'_, PyAny>, owner_pause_key: &str) -> PyResult<bool> {
    let Some(config) = tools_config(row)? else {
        return Ok(false);
    };
    match config.get_item(owner_pause_key)? {
        // `is True` identity: an integer or truthy string is not a pause.
        Some(value) => Ok(value.is_instance_of::<PyBool>() && value.is_truthy()?),
        None => Ok(false),
    }
}

#[pyfunction]
pub fn encode_grant(grant: &Bound<'_, PyAny>) -> PyResult<String> {
    Ok(encode(&node(grant)?))
}

fn node(value: &Bound<'_, PyAny>) -> PyResult<JsonNode> {
    if value.is_none() {
        return Ok(JsonNode::Null);
    }
    if value.is_instance_of::<PyBool>() {
        return Ok(JsonNode::Bool(value.is_truthy()?));
    }
    if value.is_instance_of::<PyString>() {
        return Ok(JsonNode::Text(value.extract::<String>()?));
    }
    if value.is_instance_of::<PyInt>() {
        return Ok(JsonNode::Number(
            value.str()?.to_string_lossy().into_owned(),
        ));
    }
    if value.is_instance_of::<PyFloat>() {
        return Ok(JsonNode::Number(float_literal(value)?));
    }
    if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
        let mut items = Vec::new();
        for item in value.try_iter()? {
            items.push(node(&item?)?);
        }
        return Ok(JsonNode::Array(items));
    }
    if value.is_instance_of::<PyDict>() {
        let dict = value.cast::<PyDict>()?;
        return Ok(JsonNode::Object(object_entries(dict)?));
    }
    Err(PyTypeError::new_err(format!(
        "Object of type {} is not JSON serializable",
        value.get_type().name()?.to_string_lossy()
    )))
}

fn float_literal(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let number: f64 = value.extract()?;
    if number.is_nan() {
        return Ok("NaN".to_owned());
    }
    if number.is_infinite() {
        return Ok(if number.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_owned());
    }
    Ok(value.repr()?.to_string_lossy().into_owned())
}

fn object_entries<'py>(dict: &Bound<'py, PyDict>) -> PyResult<Vec<(String, JsonNode)>> {
    let items: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)> = dict.iter().collect();
    // Python's `sorted(dct.items())` compares keys with `<`; two keys of one
    // dict are never equal, so values never take part in the comparison.
    let mut ordered: Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)> = Vec::with_capacity(items.len());
    for (key, item) in items {
        let mut index = ordered.len();
        while index > 0 {
            if key.lt(&ordered[index - 1].0)? {
                index -= 1;
            } else {
                break;
            }
        }
        ordered.insert(index, (key, item));
    }
    let mut entries = Vec::with_capacity(ordered.len());
    for (key, item) in ordered {
        entries.push((json_key(&key)?, node(&item)?));
    }
    Ok(entries)
}

fn json_key(key: &Bound<'_, PyAny>) -> PyResult<String> {
    if key.is_instance_of::<PyString>() {
        return key.extract::<String>();
    }
    if key.is_instance_of::<PyFloat>() {
        return float_literal(key);
    }
    if key.is_instance_of::<PyBool>() {
        return Ok(if key.is_truthy()? { "true" } else { "false" }.to_owned());
    }
    if key.is_none() {
        return Ok("null".to_owned());
    }
    if key.is_instance_of::<PyInt>() {
        return Ok(key.str()?.to_string_lossy().into_owned());
    }
    Err(PyTypeError::new_err(format!(
        "keys must be str, int, float, bool or None, not {}",
        key.get_type().name()?.to_string_lossy()
    )))
}
