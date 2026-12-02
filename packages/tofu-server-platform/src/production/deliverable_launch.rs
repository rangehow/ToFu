#![forbid(unsafe_code)]
//! Declared artifact contract validation, document brief/input resolution,
//! preflight filesystem/executable checks, error classification, contract
//! digest, and outcome exit status (`lib/production/deliverable_launch.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    canonical_json_py_default, payload_obj, py_float, py_single_quote_repr, py_str,
    py_str_or_empty, py_truthy, round_ties_even, sha256_hex,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use url::Url;

const CONTRACT_SCHEMA_VERSION: i64 = 1;
const MEASURED_OUTCOMES: &[&str] = &["scored", "timeout", "harness_error"];
const TOP_FIELDS: &[&str] = &[
    "schema_version",
    "kind",
    "inputs",
    "parameters",
    "output_dir",
    "model",
    "budget",
    "owner_user_id",
    "required_tools",
];

// Linux errno values matching `errno.EIO, EREMOTEIO, EDQUOT, ENOSPC, ESTALE, ENOTCONN, ECOMM, ETIMEDOUT`.
#[cfg(target_os = "linux")]
const INFRA_ERRNOS: &[i32] = &[5, 28, 70, 107, 110, 116, 121, 122];
#[cfg(target_os = "macos")]
const INFRA_ERRNOS: &[i32] = &[5, 28, 57, 60, 69, 70];
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const INFRA_ERRNOS: &[i32] = &[5, 28];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.deliverable_launch.load_contract" => op_load_contract(payload),
        "production.deliverable_launch.document_brief" => op_document_brief(payload),
        "production.deliverable_launch.document_inputs" => op_document_inputs(payload),
        "production.deliverable_launch.document_writable" => op_document_writable(payload),
        "production.deliverable_launch.input_check" => op_input_check(payload),
        "production.deliverable_launch.oserror_outcome" => op_oserror_outcome(payload),
        "production.deliverable_launch.check_executable" => op_check_executable(payload),
        "production.deliverable_launch.finalize_preflight" => op_finalize_preflight(payload),
        "production.deliverable_launch.contract_digest" => op_contract_digest(payload),
        "production.deliverable_launch.classify_error" => op_classify_error(payload),
        "production.deliverable_launch.finish_record" => op_finish_record(payload),
        "production.deliverable_launch.exit_status" => op_exit_status(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn is_infra_errno(code: Option<i32>) -> bool {
    code.is_some_and(|c| INFRA_ERRNOS.contains(&c))
}

fn oserror_outcome_str(code: Option<i32>) -> &'static str {
    if is_infra_errno(code) {
        "infra_error"
    } else {
        "setup_error"
    }
}

fn check_row(name: &str, ok: bool, outcome: &str, detail: &str) -> Value {
    if ok {
        json!({"check": name, "ok": true})
    } else {
        json!({"check": name, "ok": false, "outcome": outcome, "detail": detail})
    }
}

fn expand_user(raw: &str, home_dir: &str) -> String {
    if raw == "~" {
        return home_dir.to_string();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let trimmed = home_dir.trim_end_matches('/');
        return format!("{trimmed}/{rest}");
    }
    raw.to_string()
}

/// Match Python `(Path(base_dir) / os.path.expanduser(value)).absolute()`.
fn resolve_absolute(base_abs: &str, home_dir: &str, value: &str) -> String {
    let expanded = expand_user(value, home_dir);
    let joined = PathBuf::from(base_abs).join(expanded);
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        ".".to_string()
    } else {
        normalized.to_string_lossy().to_string()
    }
}

fn contract_err(msg: impl Into<String>) -> RpcResult<Value> {
    Ok(json!({"ok": false, "error": msg.into()}))
}

fn is_strict_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

fn op_load_contract(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let base_abs = obj.get("base_dir").and_then(Value::as_str).unwrap_or(".");
    let home_dir = obj.get("home_dir").and_then(Value::as_str).unwrap_or("");
    let Some(doc) = obj.get("document").and_then(Value::as_object) else {
        return contract_err("contract must be a JSON object");
    };

    let top_allowed: HashSet<&str> = TOP_FIELDS.iter().copied().collect();
    let mut unknown: Vec<&str> = doc
        .keys()
        .map(String::as_str)
        .filter(|k| !top_allowed.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return contract_err(format!("unknown contract field(s): {}", unknown.join(", ")));
    }

    let version_ok =
        doc.get("schema_version")
            .and_then(|v| if is_strict_int(v) { v.as_i64() } else { None })
            == Some(CONTRACT_SCHEMA_VERSION);
    if !version_ok {
        return contract_err(format!("schema_version must be {CONTRACT_SCHEMA_VERSION}"));
    }

    let kind_name = match doc.get("kind").and_then(Value::as_str) {
        Some(k @ ("slides" | "document")) => k,
        _ => return contract_err("kind must be one of ['document', 'slides']"),
    };

    // Kind definitions
    type KindSpec<'a> = (
        &'a [(&'a str, bool)],
        &'a [(&'a str, &'a str)],
        &'a [&'a str],
    );
    let (input_roles, param_specs, required_params): KindSpec<'_> = match kind_name {
        "slides" => (
            &[("material", false)],
            &[
                ("topic", "str"),
                ("lang", "str"),
                ("style", "str"),
                ("max_pages", "int"),
                ("creative_mode", "str"),
            ],
            &["topic"],
        ),
        "document" => (
            &[("doc_dir", true)],
            &[("draft", "str"), ("portfolio_policy", "str")],
            &[],
        ),
        _ => unreachable!(),
    };

    let empty_map = Map::new();
    let inputs = match doc.get("inputs") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return contract_err("inputs must be an object of role -> path"),
    };
    let declared_roles: HashSet<&str> = input_roles.iter().map(|(r, _)| *r).collect();
    let mut extra_roles: Vec<&str> = inputs
        .keys()
        .map(String::as_str)
        .filter(|r| !declared_roles.contains(r))
        .collect();
    if !extra_roles.is_empty() {
        extra_roles.sort();
        return contract_err(format!(
            "kind {} declares no input role(s): {}",
            py_single_quote_repr(kind_name),
            extra_roles.join(", ")
        ));
    }
    for (role, required) in input_roles {
        if *required && !inputs.contains_key(*role) {
            return contract_err(format!(
                "inputs.{role} is required for kind {}",
                py_single_quote_repr(kind_name)
            ));
        }
    }
    let mut clean_inputs = Map::new();
    for (role, val) in inputs {
        let Some(s) = val.as_str().filter(|s| !s.trim().is_empty()) else {
            return contract_err(format!("inputs.{role} must be a non-empty path string"));
        };
        clean_inputs.insert(
            role.clone(),
            Value::String(resolve_absolute(base_abs, home_dir, s)),
        );
    }

    let params = match doc.get("parameters") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return contract_err("parameters must be an object"),
    };
    for (key, value) in params {
        let expected = param_specs
            .iter()
            .find(|(k, _)| k == &key.as_str())
            .map(|(_, ty)| *ty);
        let Some(expected_ty) = expected else {
            return contract_err(format!(
                "kind {} has no parameter {}",
                py_single_quote_repr(kind_name),
                py_single_quote_repr(key)
            ));
        };
        let type_ok = match expected_ty {
            "str" => value.is_string(),
            "int" => is_strict_int(value),
            _ => false,
        };
        if !type_ok {
            return contract_err(format!("parameters.{key} must be {expected_ty}"));
        }
    }
    for req_key in required_params {
        if !params.contains_key(*req_key) {
            return contract_err(format!(
                "parameters.{req_key} is required for kind {}",
                py_single_quote_repr(kind_name)
            ));
        }
    }

    let model = match doc.get("model") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => {
            return contract_err("model must be an object with optional name and endpoint");
        }
    };
    if model.keys().any(|k| k != "name" && k != "endpoint") {
        return contract_err("model must be an object with optional name and endpoint");
    }
    for key in ["name", "endpoint"] {
        if let Some(v) = model.get(key) {
            if !v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                return contract_err(format!("model.{key} must be a non-empty string"));
            }
        }
    }
    if let Some(endpoint) = model.get("endpoint").and_then(Value::as_str) {
        let valid_url = Url::parse(endpoint).ok().is_some_and(|u| {
            matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
        });
        if !valid_url {
            return contract_err("model.endpoint must be an http(s) URL");
        }
    }

    let budget = match doc.get("budget") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return contract_err("budget must be an object with optional deadline_s"),
    };
    if budget.keys().any(|k| k != "deadline_s") {
        return contract_err("budget must be an object with optional deadline_s");
    }
    let deadline = budget.get("deadline_s").cloned().unwrap_or(Value::Null);
    if !deadline.is_null() {
        let ok = deadline.as_f64().is_some_and(|f| f.is_finite() && f > 0.0);
        if !ok {
            return contract_err("budget.deadline_s must be a positive number or null");
        }
    }

    let owner = doc.get("owner_user_id").cloned().unwrap_or(Value::Null);
    if !owner.is_null() && !is_strict_int(&owner) {
        return contract_err("owner_user_id must be an integer or null");
    }

    let empty_vec: Vec<Value> = Vec::new();
    let tools = match doc.get("required_tools") {
        None => &empty_vec,
        Some(Value::Array(arr)) => arr,
        Some(_) => return contract_err("required_tools must be a list"),
    };
    let mut clean_tools: Vec<Value> = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let valid = tool.as_object().is_some_and(|m| {
            if m.len() != 1 {
                return false;
            }
            let Some((k, v)) = m.iter().next() else {
                return false;
            };
            matches!(k.as_str(), "executable" | "python_module")
                && v.as_str().is_some_and(|s| !s.trim().is_empty())
        });
        if !valid {
            return contract_err(format!(
                "required_tools[{index}] must be {{\"executable\": name}} or {{\"python_module\": name}}"
            ));
        }
        clean_tools.push(tool.clone());
    }

    let Some(raw_out_dir) = doc
        .get("output_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return contract_err("output_dir must be a non-empty path string");
    };
    let output_dir = resolve_absolute(base_abs, home_dir, raw_out_dir);

    Ok(json!({
        "ok": true,
        "contract": {
            "schema_version": CONTRACT_SCHEMA_VERSION,
            "kind": kind_name,
            "inputs": Value::Object(clean_inputs),
            "parameters": Value::Object(params.clone()),
            "output_dir": output_dir,
            "model": Value::Object(model.clone()),
            "budget": {"deadline_s": deadline},
            "owner_user_id": owner,
            "required_tools": clean_tools,
        }
    }))
}

fn read_brief_object(doc_dir: &str, brief_file: &str) -> Result<Map<String, Value>, RpcError> {
    let path = Path::new(doc_dir).join(brief_file);
    let raw = fs::read_to_string(&path).map_err(|e| RpcError::os_error(e.to_string()))?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| RpcError::value_error(e.to_string()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| RpcError::value_error(format!("{brief_file} must hold a JSON object")))
}

fn op_document_brief(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let doc_dir = obj
        .get("doc_dir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let brief_file = obj
        .get("brief_file")
        .and_then(Value::as_str)
        .unwrap_or("brief.json");
    let brief = read_brief_object(doc_dir, brief_file)?;
    Ok(Value::Object(brief))
}

fn op_document_inputs(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let doc_dir = obj
        .get("doc_dir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let brief_file = obj
        .get("brief_file")
        .and_then(Value::as_str)
        .unwrap_or("brief.json");
    let dossier_file = obj
        .get("dossier_file")
        .and_then(Value::as_str)
        .unwrap_or("dossier.json");
    let draft = obj.get("draft").filter(|v| py_truthy(v)).map(py_str);

    let dir = Path::new(doc_dir);
    let mut rows: Vec<Value> = vec![json!([
        "document_brief",
        dir.join(brief_file).to_string_lossy(),
        "file"
    ])];
    if let Some(ref draft_path) = draft {
        rows.push(json!([
            "draft",
            dir.join(draft_path).to_string_lossy(),
            "file"
        ]));
    } else {
        rows.push(json!([
            "dossier",
            dir.join(dossier_file).to_string_lossy(),
            "file"
        ]));
    }
    let Ok(brief) = read_brief_object(doc_dir, brief_file) else {
        return Ok(Value::Array(rows));
    };
    for (field, shape) in [
        ("previous_pdf", "file"),
        ("template_dir", "dir"),
        ("main_template", "file"),
    ] {
        let Some(val) = brief.get(field) else {
            continue;
        };
        if !py_truthy(val) {
            continue;
        }
        let val_str = py_str(val);
        if field == "previous_pdf" && (draft.is_some() || val_str == "initial_draft") {
            continue;
        }
        rows.push(json!([
            format!("brief.{field}"),
            dir.join(&val_str).to_string_lossy(),
            shape
        ]));
    }
    Ok(Value::Array(rows))
}

fn op_document_writable(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let doc_dir = obj
        .get("doc_dir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let output_dir = obj
        .get("output_dir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let brief_file = obj
        .get("brief_file")
        .and_then(Value::as_str)
        .unwrap_or("brief.json");
    let mut paths: Vec<Value> = vec![Value::String(output_dir.to_string())];
    if let Ok(brief) = read_brief_object(doc_dir, brief_file) {
        if let Some(out) = brief.get("output_dir").filter(|v| py_truthy(v)) {
            let joined = Path::new(doc_dir).join(py_str(out));
            paths.push(Value::String(joined.to_string_lossy().to_string()));
        }
    }
    Ok(Value::Array(paths))
}

fn op_input_check(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let role = obj.get("role").and_then(Value::as_str).unwrap_or_default();
    let path_str = obj.get("path").and_then(Value::as_str).unwrap_or_default();
    let shape = obj.get("shape").and_then(Value::as_str).unwrap_or("file");
    let name = format!("input:{role}");
    let path = Path::new(path_str);

    match fs::metadata(path) {
        Ok(meta) => {
            if shape == "dir" {
                if !meta.is_dir() {
                    return Ok(check_row(
                        &name,
                        false,
                        "setup_error",
                        &format!("directory not found: {path_str}"),
                    ));
                }
                match fs::read_dir(path) {
                    Ok(_) => Ok(check_row(&name, true, "", "")),
                    Err(err) => Ok(check_row(
                        &name,
                        false,
                        oserror_outcome_str(err.raw_os_error()),
                        &format!("{path_str}: {err}"),
                    )),
                }
            } else {
                if !meta.is_file() {
                    return Ok(check_row(
                        &name,
                        false,
                        "setup_error",
                        &format!("file not found: {path_str}"),
                    ));
                }
                let mut f = match File::open(path) {
                    Ok(f) => f,
                    Err(err) => {
                        return Ok(check_row(
                            &name,
                            false,
                            oserror_outcome_str(err.raw_os_error()),
                            &format!("{path_str}: {err}"),
                        ));
                    }
                };
                let mut buf = [0u8; 1];
                match f.read(&mut buf) {
                    Ok(0) => Ok(check_row(
                        &name,
                        false,
                        "setup_error",
                        &format!("file is empty: {path_str}"),
                    )),
                    Ok(_) => Ok(check_row(&name, true, "", "")),
                    Err(err) => Ok(check_row(
                        &name,
                        false,
                        oserror_outcome_str(err.raw_os_error()),
                        &format!("{path_str}: {err}"),
                    )),
                }
            }
        }
        Err(err) => {
            let code = err.raw_os_error();
            if is_infra_errno(code) {
                Ok(check_row(
                    &name,
                    false,
                    "infra_error",
                    &format!("{path_str}: {err}"),
                ))
            } else if shape == "dir" {
                Ok(check_row(
                    &name,
                    false,
                    "setup_error",
                    &format!("directory not found: {path_str}"),
                ))
            } else {
                Ok(check_row(
                    &name,
                    false,
                    "setup_error",
                    &format!("file not found: {path_str}"),
                ))
            }
        }
    }
}

fn op_oserror_outcome(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let code = obj
        .get("errno")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok());
    Ok(Value::String(oserror_outcome_str(code).to_string()))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which_in_path(cmd: &str, path_env: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let cmd_path = Path::new(cmd);
    if cmd_path.components().count() > 1 {
        return is_executable_file(cmd_path);
    }
    for dir in std::env::split_paths(path_env) {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(cmd)
        } else {
            dir.join(cmd)
        };
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn op_check_executable(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let name = obj.get("name").and_then(Value::as_str).unwrap_or_default();
    let path_env = obj
        .get("path_env")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let check_name = format!("tool:{name}");
    if which_in_path(name, path_env) {
        Ok(check_row(&check_name, true, "", ""))
    } else {
        Ok(check_row(
            &check_name,
            false,
            "setup_error",
            &format!("executable not on PATH: {name}"),
        ))
    }
}

fn op_finalize_preflight(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let checks = obj
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut failed_details: Vec<String> = Vec::new();
    let mut has_infra = false;
    let mut any_failed = false;
    for row in &checks {
        let ok = row.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            any_failed = true;
            if row.get("outcome").and_then(Value::as_str) == Some("infra_error") {
                has_infra = true;
            }
            failed_details.push(py_str_or_empty(row.get("detail")));
        }
    }
    if !any_failed {
        Ok(json!({
            "ok": true,
            "outcome": null,
            "checks": checks,
            "detail": "",
        }))
    } else {
        let outcome = if has_infra {
            "infra_error"
        } else {
            "setup_error"
        };
        Ok(json!({
            "ok": false,
            "outcome": outcome,
            "checks": checks,
            "detail": failed_details.join("; "),
        }))
    }
}

fn op_contract_digest(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let contract = obj.get("contract").unwrap_or(&Value::Null);
    let serialized = canonical_json_py_default(contract);
    Ok(Value::String(sha256_hex(serialized.as_bytes())))
}

fn op_classify_error(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let chain = obj
        .get("chain")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &chain {
        let Some(im) = item.as_object() else {
            continue;
        };
        let tname = im
            .get("type_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let text = im.get("str").and_then(Value::as_str).unwrap_or_default();
        if im.get("is_infra").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "outcome": "infra_error",
                "fields": {"detail": format!("{tname}: {text}")},
            }));
        }
        let errno_code = im
            .get("errno")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        if is_infra_errno(errno_code) {
            return Ok(json!({
                "outcome": "infra_error",
                "fields": {"detail": format!("{tname}: {text}")},
            }));
        }
    }
    let deadline_hit = obj
        .get("deadline_hit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let top_type = obj
        .get("top_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let top_str = obj
        .get("top_str")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if obj.get("is_stage_aborted").and_then(Value::as_bool) == Some(true) {
        if deadline_hit {
            return Ok(json!({
                "outcome": "timeout",
                "fields": {"detail": top_str},
            }));
        }
        return Ok(json!({
            "outcome": "harness_error",
            "fields": {"detail": format!("aborted without a deadline: {top_str}")},
        }));
    }
    if obj.get("is_stage_failed").and_then(Value::as_bool) == Some(true) {
        let stage = obj.get("stage").and_then(Value::as_str).unwrap_or_default();
        let detail = obj
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let errors: Vec<Value> = obj
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|e| Value::String(py_str(e))).collect())
            .unwrap_or_default();
        return Ok(json!({
            "outcome": "scored",
            "fields": {
                "delivered": false,
                "stage": stage,
                "detail": detail,
                "errors": errors,
            },
        }));
    }
    Ok(json!({
        "outcome": "harness_error",
        "fields": {"detail": format!("{top_type}: {top_str}")},
    }))
}

fn op_finish_record(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let mut record = obj
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let elapsed_s = round_ties_even(py_float(obj.get("elapsed_s")).unwrap_or(0.0), 3);
    if let Some(num) = serde_json::Number::from_f64(elapsed_s) {
        record.insert("elapsed_s".to_string(), Value::Number(num));
    }
    let expired = obj.get("expired").and_then(Value::as_bool).unwrap_or(false);
    if obj.get("succeeded").and_then(Value::as_bool) == Some(true) {
        record.insert(
            "outcome".to_string(),
            Value::String(if expired { "timeout" } else { "scored" }.to_string()),
        );
        record.insert("delivered".to_string(), Value::Bool(!expired));
        if let Some(artifact) = obj.get("artifact") {
            record.insert("artifact".to_string(), artifact.clone());
            if expired {
                record.insert(
                    "detail".to_string(),
                    Value::String("recipe returned after the explicit deadline".to_string()),
                );
                record.insert("partial_artifact".to_string(), artifact.clone());
            }
        }
        if let Some(summary) = obj.get("summary") {
            record.insert("summary".to_string(), summary.clone());
        }
    }
    Ok(Value::Object(record))
}

fn op_exit_status(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let outcome = obj
        .get("outcome")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("outcome"))?;
    let delivered = obj.get("delivered").is_some_and(py_truthy);
    let code: i64 = if outcome == "scored" && delivered {
        0
    } else if MEASURED_OUTCOMES.contains(&outcome) {
        2
    } else {
        1
    };
    Ok(Value::Number(code.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_int_rejects_float_and_bool() {
        let base = "/tmp/test-base";
        for bad in [json!(true), json!(false), json!(1.0), json!("1"), json!(2)] {
            let res = dispatch(
                "production.deliverable_launch.load_contract",
                &json!({
                    "base_dir": base,
                    "home_dir": "/home/u",
                    "document": {
                        "schema_version": bad,
                        "kind": "slides",
                        "output_dir": "out",
                        "parameters": {"topic": "T"}
                    }
                }),
            )
            .unwrap();
            assert_eq!(res["ok"], false);
            assert_eq!(res["error"], "schema_version must be 1");
        }
    }

    #[test]
    fn valid_slides_resolves_relative_paths() {
        let res = dispatch(
            "production.deliverable_launch.load_contract",
            &json!({
                "base_dir": "/tmp/base",
                "home_dir": "/home/u",
                "document": {
                    "schema_version": 1,
                    "kind": "slides",
                    "inputs": {"material": "material.md"},
                    "output_dir": "out",
                    "parameters": {"topic": "T", "max_pages": 3}
                }
            }),
        )
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(
            res["contract"]["inputs"]["material"],
            "/tmp/base/material.md"
        );
        assert_eq!(res["contract"]["output_dir"], "/tmp/base/out");
    }
}
