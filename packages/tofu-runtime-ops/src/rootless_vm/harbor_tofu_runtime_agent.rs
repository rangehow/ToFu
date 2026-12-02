//! Harbor adapter helpers for production Tofu AgentRuntime (`rootless_vm/harbor_tofu_runtime_agent.py`).

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    canonical_sha256, has_parent_dir, normalize_posix_lexical, opt_bool, opt_i64, opt_str,
    py_repr_str, req_str, sha256_bytes, sha256_file,
};

const HARBOR_EVIDENCE_SCHEMA: &str = "tofu.harbor-production-kimi-evidence/v1";

fn decode_utf8_ignore(mut bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    out.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap());
                }
                match err.error_len() {
                    Some(bad_len) => bytes = &bytes[valid_up_to + bad_len..],
                    None => break,
                }
            }
        }
    }
    out
}

fn bounded_timeout_inner(value: Option<&Value>, default: i64) -> i64 {
    let Some(v) = value.filter(|v| !v.is_null()) else {
        return default;
    };
    let parsed = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    match parsed {
        Some(f) if f.is_finite() => (f.ceil() as i64).clamp(1, 1800),
        _ => default,
    }
}

fn bounded_output_inner(
    stdout: Option<&str>,
    stderr: Option<&str>,
    return_code: i64,
    suffix: &str,
) -> (String, Value) {
    let mut rendered = format!("exit_code={return_code}\n");
    if let Some(out) = stdout.filter(|s| !s.is_empty()) {
        rendered.push_str("stdout:\n");
        rendered.push_str(out);
    }
    if let Some(err) = stderr.filter(|s| !s.is_empty()) {
        rendered.push_str("\nstderr:\n");
        rendered.push_str(err);
    }
    rendered.push_str(suffix);
    let limit: usize = 24 * 1024;
    let encoded = rendered.as_bytes();
    let raw_bytes = encoded.len();
    let raw_sha256 = sha256_bytes(encoded);
    let was_truncated = raw_bytes > limit;
    if was_truncated {
        let marker = b"\n...[tool output truncated by Harbor adapter]...\n";
        let content_budget = limit - marker.len();
        let head_bytes = content_budget / 2;
        let tail_bytes = content_budget - head_bytes;
        let head = decode_utf8_ignore(&encoded[..head_bytes]);
        let tail = decode_utf8_ignore(&encoded[encoded.len() - tail_bytes..]);
        let marker_str = std::str::from_utf8(marker).unwrap();
        rendered = format!("{head}{marker_str}{tail}");
    }
    let vis_bytes = rendered.len();
    let vis_sha256 = sha256_bytes(rendered.as_bytes());
    (
        rendered,
        json!({
            "rawBytes": raw_bytes,
            "visibleBytes": vis_bytes,
            "truncated": was_truncated,
            "rawResultSha256": raw_sha256,
            "visibleResultSha256": vis_sha256,
        }),
    )
}

fn literal_result_inner(content: &str) -> (String, Value) {
    let visible_bytes = content.len();
    let sha = sha256_bytes(content.as_bytes());
    (
        content.to_string(),
        json!({
            "rawBytes": visible_bytes,
            "visibleBytes": visible_bytes,
            "truncated": false,
            "rawResultSha256": sha,
            "visibleResultSha256": sha,
        }),
    )
}

fn usage_int_inner(usage: &Map<String, Value>, keys: &[&str]) -> i64 {
    for key in keys {
        let Some(val) = usage.get(*key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let parsed = match val {
            Value::Number(n) => n.as_i64().or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        };
        if let Some(v) = parsed {
            return v.max(0);
        }
    }
    0
}

fn guest_os_version_inner(uname_sr: Option<&str>) -> String {
    let parts: Vec<&str> = uname_sr.unwrap_or("").split_whitespace().collect();
    if parts.len() < 2 {
        return String::new();
    }
    let sysname = parts[0];
    let release = parts[1];
    let short = if sysname == "Linux" {
        release.split('-').next().unwrap_or(release)
    } else {
        release
    };
    format!("{sysname} {short}").trim().to_string()
}

fn guest_environment_message_inner(
    project_path: &str,
    is_git: bool,
    guest_os_version: &str,
    guest_workspace: &str,
) -> String {
    let git_str = if is_git { "true" } else { "false" };
    [
        "# Environment".to_string(),
        "You have been invoked in the following environment: ".to_string(),
        format!(" - Primary working directory: {project_path}"),
        format!("   - Is a git repository: {git_str}"),
        " - Platform: linux".to_string(),
        " - Shell: bash".to_string(),
        format!(" - OS Version: {guest_os_version}"),
        format!(
            " - Sandbox shell: custom__run_command executes inside the \
             isolated task guest whose workspace is {guest_workspace} — the \
             same files as the primary working directory above, reached \
             through the host-mounted guest rootfs. Use guest-absolute \
             ({guest_workspace}/...) or relative paths in shell commands; \
             host-absolute paths exist only for the file tools."
        ),
    ]
    .join("\n")
}

fn guest_cwd_inner(working_dir: Option<&str>, guest_rootfs: &str) -> OpsResult<Option<String>> {
    let raw = working_dir.unwrap_or("");
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return Ok(None);
    }
    let rootfs = guest_rootfs.trim_end_matches('/');
    if !rootfs.is_empty() {
        if text == rootfs {
            return Ok(Some("/".to_string()));
        }
        let prefix = format!("{rootfs}/");
        if let Some(rest) = text.strip_prefix(&prefix) {
            text = format!("/{rest}");
        }
    }
    let norm = normalize_posix_lexical(&text);
    let path = Path::new(&norm);
    if !path.is_absolute() || has_parent_dir(path) {
        return Err(OpsError::value_error(format!(
            "working_dir must be a guest-absolute path without '..': {}",
            py_repr_str(raw)
        )));
    }
    Ok(Some(norm))
}

pub fn op_runtime_agent_model_routing(payload: &Value) -> OpsResult<Value> {
    let spec = payload
        .get("spec")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("missing object 'spec'"))?;
    let creator_id = spec
        .get("creator_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("spec missing creator_id"))?;
    let model_id = spec
        .get("model_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("spec missing model_id"))?;
    let creator_name = spec
        .get("creator_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let display_name = spec
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let wire_model_id = spec
        .get("wire_model_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec_ctx_window = spec
        .get("context_window")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let official_context = opt_i64(payload, "official_context").unwrap_or(0);
    let base_url = req_str(payload, "base_url")?;
    let thinking_format = opt_str(payload, "thinking_format").unwrap_or("");

    let provider_id = "harbor-benchmark";
    let access_id = format!("{provider_id}-access");
    let connection_id = format!("{provider_id}-connection");
    let credential_id = format!("{provider_id}-credential");
    let secret_reference = format!("{provider_id}-secret");
    let offering_id = format!("{provider_id}-offering");
    let model_ref = json!({ "creator_id": creator_id, "model_id": model_id });

    let document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 0,
        "creators": [{
            "creator_id": creator_id,
            "name": creator_name,
        }],
        "models": [{
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": display_name,
            "capabilities": ["text", "thinking", "tools"],
            "context_window": official_context,
            "quality_rank": 10,
        }],
        "providers": [{
            "provider_id": provider_id,
            "name": "Harbor benchmark host access",
            "scope": "owner",
        }],
        "provider_accesses": [{
            "provider_access_id": access_id,
            "provider_id": provider_id,
            "enabled": true,
            "quota_policy": {},
        }],
        "connections": [{
            "connection_id": connection_id,
            "provider_access_id": access_id,
            "base_url": base_url,
            "protocol": "openai",
            "enabled": true,
            "priority": 0,
            "extra_headers": {},
            "thinking_format": thinking_format,
        }],
        "credentials": [{
            "credential_id": credential_id,
            "provider_access_id": access_id,
            "kind": "api_key",
            "secret_reference": secret_reference,
            "key_hint": "configured",
            "enabled": true,
            "authorization": {
                "connection_ids": [connection_id],
                "models": [model_ref],
            },
            "quota_policy": {},
        }],
        "offerings": [{
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "identity_state": "confirmed",
            "model": model_ref,
            "enabled": true,
            "capabilities": ["text", "thinking", "tools"],
            "context_window": spec_ctx_window,
            "priority": 0,
        }],
        "deployments": [{
            "deployment_id": format!("{provider_id}-deployment"),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": wire_model_id,
            "enabled": true,
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 0,
        }],
    });
    Ok(json!({
        "document": document,
        "model": model_ref,
        "routing": { "preferred_provider_id": provider_id },
        "secret_reference": secret_reference,
    }))
}

pub fn op_runtime_agent_helpers(payload: &Value) -> OpsResult<Value> {
    let action = req_str(payload, "action")?;
    match action {
        "canonical_sha256" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(json!({ "sha256": canonical_sha256(value)? }))
        }
        "bounded_timeout" => {
            let default = opt_i64(payload, "default").unwrap_or(480);
            Ok(json!({ "timeout": bounded_timeout_inner(payload.get("value"), default) }))
        }
        "bounded_output" => {
            let stdout = opt_str(payload, "stdout");
            let stderr = opt_str(payload, "stderr");
            let rc = opt_i64(payload, "return_code").unwrap_or(0);
            let suffix = opt_str(payload, "suffix").unwrap_or("");
            let (content, audit) = bounded_output_inner(stdout, stderr, rc, suffix);
            Ok(json!({ "content": content, "audit": audit }))
        }
        "literal_result" => {
            let content = req_str(payload, "content")?;
            let (c, audit) = literal_result_inner(content);
            Ok(json!({ "content": c, "audit": audit }))
        }
        "usage_int" => {
            let empty = Map::new();
            let usage = payload
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let keys: Vec<&str> = payload
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            Ok(json!({ "value": usage_int_inner(usage, &keys) }))
        }
        "guest_os_version" => Ok(json!({
            "version": guest_os_version_inner(opt_str(payload, "uname_sr"))
        })),
        "guest_environment_message" => Ok(json!({
            "message": guest_environment_message_inner(
                req_str(payload, "project_path")?,
                opt_bool(payload, "is_git", false),
                opt_str(payload, "guest_os_version").unwrap_or(""),
                req_str(payload, "guest_workspace")?,
            )
        })),
        "guest_cwd" => {
            let wd = opt_str(payload, "working_dir");
            let rootfs = opt_str(payload, "guest_rootfs").unwrap_or("");
            Ok(json!({ "cwd": guest_cwd_inner(wd, rootfs)? }))
        }
        "atomic_private_json" => {
            let path = Path::new(req_str(payload, "path")?);
            let data = payload.get("payload").unwrap_or(&Value::Null);
            super::common::atomic_write_private_json(path, data, false, true)?;
            Ok(json!({ "ok": true }))
        }
        "prepare_run" => {
            let mut runtime_config = payload
                .get("runtime_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            runtime_config.insert("disableModelFallback".into(), Value::Bool(true));
            let reasoning_effort = opt_str(payload, "reasoning_effort").unwrap_or("high");
            if reasoning_effort != "default" {
                runtime_config.insert("thinking".into(), json!(reasoning_effort));
            }
            let production = opt_bool(payload, "production", false);
            let instruction = req_str(payload, "instruction")?;
            let mut environment_message = String::new();
            if production {
                let project_path = req_str(payload, "project_path")?;
                let guest_workspace = req_str(payload, "guest_workspace")?;
                let guest_os_version = opt_str(payload, "guest_os_version").unwrap_or("");
                let is_git = opt_bool(payload, "is_git", false);
                let tool_catalog = payload
                    .get("tool_catalog")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                runtime_config.insert("projectPath".into(), json!(project_path));
                runtime_config.insert("_explicitToolSchemas".into(), tool_catalog);
                if !guest_os_version.is_empty() {
                    let mut blocks = runtime_config
                        .get("systemPromptBlocks")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut disabled: Vec<String> = blocks
                        .get("disabled")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .map(|v| match v {
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if !disabled.iter().any(|s| s == "environment") {
                        disabled.push("environment".into());
                    }
                    blocks.insert(
                        "disabled".into(),
                        Value::Array(disabled.into_iter().map(Value::String).collect()),
                    );
                    runtime_config.insert("systemPromptBlocks".into(), Value::Object(blocks));
                    environment_message = guest_environment_message_inner(
                        project_path,
                        is_git,
                        guest_os_version,
                        guest_workspace,
                    );
                }
            }
            let initial_messages = if production {
                let mut msgs = vec![json!({ "role": "user", "content": instruction })];
                if !environment_message.is_empty() {
                    msgs.push(json!({ "role": "user", "content": environment_message }));
                }
                msgs
            } else {
                let sys_prompt = req_str(payload, "system_prompt")?;
                vec![
                    json!({ "role": "system", "content": sys_prompt }),
                    json!({ "role": "user", "content": instruction }),
                ]
            };
            Ok(json!({
                "runtime_config": Value::Object(runtime_config),
                "environment_message": environment_message,
                "initial_messages": initial_messages,
            }))
        }
        "tool_audit_row" => {
            let call_id = req_str(payload, "call_id")?;
            let tool_name = opt_str(payload, "tool_name").unwrap_or("");
            let arguments = payload
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tool_result = opt_str(payload, "result").unwrap_or("");
            let is_error = opt_bool(payload, "is_error", false);
            let resolution_accepted = opt_bool(payload, "resolution_accepted", false);
            let observed_at = opt_i64(payload, "observed_at").unwrap_or(0);
            let started_at = opt_i64(payload, "tool_started_at").unwrap_or(0);
            let resolved_at = opt_i64(payload, "resolved_at").unwrap_or(0);
            let mut row = Map::new();
            row.insert("callId".into(), json!(call_id));
            row.insert("toolName".into(), json!(tool_name));
            row.insert("arguments".into(), arguments);
            row.insert("result".into(), json!(tool_result));
            row.insert("isError".into(), json!(is_error));
            row.insert("resolutionAccepted".into(), json!(resolution_accepted));
            row.insert("observedAtUnixNs".into(), json!(observed_at));
            row.insert("resolvedAtUnixNs".into(), json!(resolved_at));
            row.insert(
                "durationMs".into(),
                json!((resolved_at - started_at) as f64 / 1_000_000.0),
            );
            if let Some(audit) = payload.get("result_audit").and_then(Value::as_object) {
                if let Some(sha) = audit.get("visibleResultSha256") {
                    row.insert("resultSha256".into(), sha.clone());
                }
                for (k, v) in audit {
                    row.insert(k.clone(), v.clone());
                }
            }
            Ok(Value::Object(row))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown runtime_agent helper action: {action}"
        ))),
    }
}

pub fn op_runtime_agent_atif(payload: &Value) -> OpsResult<Value> {
    let instruction = req_str(payload, "instruction")?;
    let final_output = req_str(payload, "final_output")?;
    let empty_map = Map::new();
    let usage = payload
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let tool_audit = payload
        .get("tool_audit")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let experiment_arm = req_str(payload, "experiment_arm")?;
    let runtime_config_sha256 = req_str(payload, "runtime_config_sha256")?;
    let prompt_contract_sha256 = req_str(payload, "prompt_contract_sha256")?;
    let model = req_str(payload, "model")?;
    let system_message = req_str(payload, "system_message")?;
    let tool_schema_sha256 = req_str(payload, "tool_schema_sha256")?;
    let tool_surface = opt_str(payload, "tool_surface").unwrap_or("exclusive");
    let version = req_str(payload, "version")?;
    let tool_definitions = payload
        .get("tool_definitions")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));

    let mut steps: Vec<Value> = vec![
        json!({ "step_id": 1, "source": "system", "message": system_message }),
        json!({ "step_id": 2, "source": "user", "message": instruction }),
    ];
    for row in tool_audit {
        let Some(r) = row.as_object() else { continue };
        let call_id = r.get("callId").cloned().unwrap_or(Value::Null);
        let tool_name = r.get("toolName").cloned().unwrap_or(Value::Null);
        let arguments = r.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let result = r.get("result").cloned().unwrap_or_else(|| json!(""));
        steps.push(json!({
            "step_id": steps.len() + 1,
            "source": "agent",
            "model_name": model,
            "message": "",
            "llm_call_count": 0,
            "tool_calls": [{
                "tool_call_id": call_id,
                "function_name": tool_name,
                "arguments": arguments,
            }],
            "observation": {
                "results": [{
                    "source_call_id": call_id,
                    "content": result,
                }]
            },
        }));
    }
    let prompt_tokens = usage_int_inner(usage, &["prompt_tokens", "input_tokens"]);
    let completion_tokens = usage_int_inner(usage, &["completion_tokens", "output_tokens"]);
    let llm_calls = usage
        .get("apiRounds")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    steps.push(json!({
        "step_id": steps.len() + 1,
        "source": "agent",
        "model_name": model,
        "message": final_output,
        "llm_call_count": llm_calls,
        "metrics": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
        },
    }));
    let total_steps = steps.len();
    Ok(json!({
        "schema_version": "ATIF-v1.7",
        "agent": {
            "name": "tofu-kimi-runtime",
            "version": version,
            "model_name": model,
            "tool_definitions": tool_definitions,
            "extra": {
                "credential_boundary": "harbor-host-only",
                "harness_profile": "tofu-kimi",
                "experiment_arm": experiment_arm,
                "tool_surface": tool_surface,
                "runtime_config_sha256": runtime_config_sha256,
                "prompt_contract_sha256": prompt_contract_sha256,
                "tool_schema_sha256": tool_schema_sha256,
            },
        },
        "steps": steps,
        "notes": "Production AgentRuntime native events are retained separately; explicit model reasoning is intentionally absent from ATIF.",
        "final_metrics": {
            "total_prompt_tokens": prompt_tokens,
            "total_completion_tokens": completion_tokens,
            "total_steps": total_steps,
        },
    }))
}

pub fn op_runtime_agent_init_validate(payload: &Value) -> OpsResult<Value> {
    let model = req_str(payload, "model")?;
    let model_name = opt_str(payload, "model_name");
    let mut allowed_models: Vec<String> = payload
        .get("allowed_models")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    allowed_models.sort();
    if !allowed_models.iter().any(|m| m == model) {
        return Err(OpsError::value_error(format!(
            "TofuKimiRuntimeAgent model must be one of {}",
            allowed_models.join(", ")
        )));
    }
    if model_name != Some(model) {
        return Err(OpsError::value_error(
            "TofuKimiRuntimeAgent requires model_name to equal its pinned benchmark model",
        ));
    }
    let runtime_config = payload
        .get("runtime_config")
        .ok_or_else(|| OpsError::value_error("missing 'runtime_config'"))?;
    let expected_sha = req_str(payload, "runtime_config_sha256")?.to_ascii_lowercase();
    if canonical_sha256(runtime_config)? != expected_sha {
        return Err(OpsError::value_error("Tofu runtime config digest mismatch"));
    }
    let reasoning_effort = opt_str(payload, "reasoning_effort")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        reasoning_effort.as_str(),
        "default" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    ) {
        return Err(OpsError::value_error("unsupported Tofu thinking setting"));
    }
    let timeout_sec = opt_i64(payload, "timeout_sec").unwrap_or(0);
    if !(1..=86_400).contains(&timeout_sec) {
        return Err(OpsError::value_error(
            "timeout_sec must be between 1 and 86400",
        ));
    }
    let command_timeout_sec = opt_i64(payload, "command_timeout_sec").unwrap_or(0);
    if !(1..=1_800).contains(&command_timeout_sec) {
        return Err(OpsError::value_error(
            "command_timeout_sec must be between 1 and 1800",
        ));
    }
    let allowed_surfaces: Vec<String> = payload
        .get("allowed_tool_surfaces")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let tool_surface = opt_str(payload, "tool_surface")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !allowed_surfaces.iter().any(|s| s == &tool_surface) {
        return Err(OpsError::value_error(format!(
            "TofuKimiRuntimeAgent tool_surface must be one of {}",
            allowed_surfaces.join(", ")
        )));
    }
    let ws_raw = opt_str(payload, "guest_workspace").unwrap_or("");
    let ws_norm = normalize_posix_lexical(ws_raw);
    let ws_path = Path::new(&ws_norm);
    if !ws_path.is_absolute() || has_parent_dir(ws_path) {
        return Err(OpsError::value_error(
            "guest_workspace must be an absolute guest path without '..'",
        ));
    }
    Ok(json!({
        "runtime_config_sha256": expected_sha,
        "reasoning_effort": reasoning_effort,
        "timeout_sec": timeout_sec,
        "command_timeout_sec": command_timeout_sec,
        "tool_surface": tool_surface,
        "guest_workspace": ws_norm,
    }))
}

pub fn op_runtime_agent_tool_prep(payload: &Value) -> OpsResult<Value> {
    let tool_surface = opt_str(payload, "tool_surface").unwrap_or("exclusive");
    let command_timeout_sec = opt_i64(payload, "command_timeout_sec").unwrap_or(480);
    let event = payload.get("event").and_then(Value::as_object);
    let name = event
        .and_then(|e| e.get("toolName"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = payload.get("state").and_then(Value::as_object);
    let ran_command = state
        .and_then(|s| s.get("ranCommand"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_success = state
        .and_then(|s| s.get("lastSuccessfulCommand"))
        .and_then(Value::as_str);
    let guest_rootfs = state
        .and_then(|s| s.get("guestRootfs"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let Some(arguments) = event
        .and_then(|e| e.get("arguments"))
        .and_then(Value::as_object)
    else {
        let (c, a) = literal_result_inner("Error: tool arguments must be a JSON object");
        return Ok(json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }));
    };

    if name == "custom__run_command" {
        let cmd = arguments.get("command").and_then(Value::as_str);
        if cmd.is_none_or(|s| s.trim().is_empty()) {
            let (c, a) = literal_result_inner("Error: command must be a non-empty string");
            return Ok(
                json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }),
            );
        }
        let cmd_str = cmd.unwrap();
        if cmd_str.chars().count() > 32 * 1024 {
            let (c, a) = literal_result_inner("Error: command exceeds 32 KiB");
            return Ok(
                json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }),
            );
        }
        let mut exec_kwargs = Map::new();
        exec_kwargs.insert("command".into(), json!(cmd_str));
        let timeout = if tool_surface == "production" {
            let tval = arguments
                .get("timeout_s")
                .or_else(|| arguments.get("timeout_sec"));
            let t = bounded_timeout_inner(tval, command_timeout_sec);
            let wd = arguments.get("working_dir").and_then(Value::as_str);
            match guest_cwd_inner(wd, guest_rootfs) {
                Ok(Some(cwd)) => {
                    exec_kwargs.insert("cwd".into(), json!(cwd));
                }
                Ok(None) => {}
                Err(err) => {
                    let (c, a) = literal_result_inner(&format!("Error: {}", err.message));
                    return Ok(
                        json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }),
                    );
                }
            }
            t
        } else {
            bounded_timeout_inner(arguments.get("timeout_sec"), command_timeout_sec)
        };
        exec_kwargs.insert("timeout_sec".into(), json!(timeout));
        return Ok(json!({
            "action": "exec",
            "kind": "run",
            "command": cmd_str,
            "exec_kwargs": Value::Object(exec_kwargs),
        }));
    }

    if name != "custom__submit_result" {
        let (c, a) =
            literal_result_inner(&format!("Error: unsupported tool {}", py_repr_str(name)));
        return Ok(json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }));
    }
    let summary = arguments.get("summary").and_then(Value::as_str);
    let validation = arguments.get("validation_command").and_then(Value::as_str);
    let err_msg = if !ran_command {
        Some("Error: custom__run_command must be used first")
    } else if summary.is_none_or(|s| s.trim().is_empty()) {
        Some("Error: summary must be a non-empty string")
    } else if validation.is_none_or(|s| s.trim().is_empty()) {
        Some("Error: validation_command must be non-empty")
    } else if validation.unwrap().chars().count() > 32 * 1024 {
        Some("Error: validation_command exceeds 32 KiB")
    } else {
        None
    };
    if let Some(msg) = err_msg {
        let (c, a) = literal_result_inner(msg);
        return Ok(json!({ "action": "immediate", "content": c, "is_error": true, "audit": a }));
    }
    let val_str = validation.unwrap();
    let sum_trimmed: String = summary.unwrap().trim().chars().take(4096).collect();
    if last_success == Some(val_str) {
        let (c, a) = literal_result_inner(
            "exit_code=0\nstdout:\nReused the immediately preceding \
             successful validation. Return the final answer now.",
        );
        return Ok(json!({
            "action": "immediate",
            "content": c,
            "is_error": false,
            "audit": a,
            "submitted_summary": sum_trimmed,
        }));
    }
    let timeout = bounded_timeout_inner(arguments.get("timeout_sec"), command_timeout_sec);
    Ok(json!({
        "action": "exec",
        "kind": "submit",
        "command": val_str,
        "summary": sum_trimmed,
        "exec_kwargs": {
            "command": val_str,
            "timeout_sec": timeout,
        },
    }))
}

pub fn op_runtime_agent_build_metadata(payload: &Value) -> OpsResult<Value> {
    let runtime_evidence_path = Path::new(req_str(payload, "runtime_evidence_path")?);
    let events_path = Path::new(req_str(payload, "events_path")?);
    let tool_audit_path = Path::new(req_str(payload, "tool_audit_path")?);
    let production = opt_bool(payload, "production", false);
    let system_prompt = opt_str(payload, "system_prompt").unwrap_or("");
    let final_output = opt_str(payload, "final_output").unwrap_or("");
    let started_at = opt_i64(payload, "started_at").unwrap_or(0);
    let first_event_at = opt_i64(payload, "first_event_at").unwrap_or(0);
    let completed_at = opt_i64(payload, "completed_at").unwrap_or(0);
    let wall_ms = ((completed_at - started_at) as f64) / 1_000_000.0;

    let runtime_evidence_sha = sha256_file(runtime_evidence_path)?;
    let native_events_sha = sha256_file(events_path)?;
    let tool_audit_sha = sha256_file(tool_audit_path)?;

    let mut metadata = Map::new();
    metadata.insert("contractVersion".into(), json!(HARBOR_EVIDENCE_SCHEMA));
    metadata.insert("model".into(), json!(req_str(payload, "model")?));
    metadata.insert(
        "tofuVersion".into(),
        json!(req_str(payload, "tofu_version")?),
    );
    metadata.insert(
        "providerFace".into(),
        json!(req_str(payload, "provider_face")?),
    );
    metadata.insert(
        "providerSlotId".into(),
        json!(req_str(payload, "provider_slot_id")?),
    );
    metadata.insert(
        "experimentArm".into(),
        json!(req_str(payload, "experiment_arm")?),
    );
    metadata.insert(
        "toolSurface".into(),
        json!(req_str(payload, "tool_surface")?),
    );
    metadata.insert(
        "runtimeConfigSha256".into(),
        json!(req_str(payload, "runtime_config_sha256")?),
    );
    metadata.insert(
        "promptContractSha256".into(),
        json!(req_str(payload, "prompt_contract_sha256")?),
    );
    metadata.insert(
        "toolSchemaSha256".into(),
        json!(req_str(payload, "tool_schema_sha256")?),
    );
    metadata.insert(
        "harborPromptSha256".into(),
        if production {
            Value::Null
        } else {
            json!(sha256_bytes(system_prompt.as_bytes()))
        },
    );
    metadata.insert("credentialBoundary".into(), json!("harbor-host-only"));
    metadata.insert("agentRunStartedAtUnixNs".into(), json!(started_at));
    metadata.insert(
        "firstNativeEventObservedAtUnixNs".into(),
        json!(first_event_at),
    );
    metadata.insert("agentCompletedAtUnixNs".into(), json!(completed_at));
    metadata.insert("agentRunWallMs".into(), json!(wall_ms));
    metadata.insert(
        "runtimeEvidence".into(),
        json!("tofu-kimi-evidence/runtime-evidence.json"),
    );
    metadata.insert(
        "nativeEvents".into(),
        json!("tofu-kimi-evidence/events.jsonl"),
    );
    metadata.insert(
        "toolAudit".into(),
        json!("tofu-kimi-evidence/tool-audit.json"),
    );
    metadata.insert("runtimeEvidenceSha256".into(), json!(runtime_evidence_sha));
    metadata.insert("nativeEventsSha256".into(), json!(native_events_sha));
    metadata.insert("toolAuditSha256".into(), json!(tool_audit_sha));
    metadata.insert(
        "toolCalls".into(),
        json!(opt_i64(payload, "tool_calls").unwrap_or(0)),
    );
    metadata.insert(
        "submitted".into(),
        json!(opt_bool(payload, "submitted", false)),
    );
    metadata.insert(
        "status".into(),
        json!(opt_str(payload, "status").unwrap_or("")),
    );
    metadata.insert(
        "finishReason".into(),
        payload.get("finish_reason").cloned().unwrap_or(Value::Null),
    );
    metadata.insert(
        "finalOutputSha256".into(),
        json!(sha256_bytes(final_output.as_bytes())),
    );

    if production {
        let prod_prompt = opt_str(payload, "production_system_prompt").unwrap_or("");
        let guest_os = opt_str(payload, "guest_os_version").unwrap_or("");
        let env_msg = opt_str(payload, "environment_message").unwrap_or("");
        metadata.insert(
            "productionSurface".into(),
            json!({
                "projectPath": opt_str(payload, "project_path").unwrap_or(""),
                "guestWorkspace": opt_str(payload, "guest_workspace").unwrap_or("/app"),
                "guestOsVersion": if guest_os.is_empty() { Value::Null } else { json!(guest_os) },
                "environmentBlock": if env_msg.is_empty() { "host-fallback" } else { "guest-override" },
                "toolCatalogSha256": opt_str(payload, "tool_catalog_sha256").unwrap_or(""),
                "systemPromptSha256": if prod_prompt.is_empty() {
                    Value::Null
                } else {
                    json!(sha256_bytes(prod_prompt.as_bytes()))
                },
                "searchEnabled": opt_bool(payload, "search_enabled", false),
            }),
        );
    }
    if let Some(rf) = payload.get("runtime_failure").filter(|v| !v.is_null()) {
        metadata.insert("runtimeFailure".into(), rf.clone());
    }
    Ok(Value::Object(metadata))
}
