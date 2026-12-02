//! Codex 0.149.1 guest agent validation, ATIF builder, commands, and metadata (`rootless_vm/harbor_codex_kimi_agent.py`).

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    atomic_write_private_bytes, check_existing_private_dir, opt_i64, opt_str, opt_u32, req_str,
    sha256_file, shlex_join, shlex_quote,
};

const GUEST_ROOT: &str = "/var/tmp/tofu-codex-kimi";
const EVIDENCE_SCHEMA: &str = "tofu-codex-kimi-guest-evidence/v1";

pub fn op_atomic_private_text(payload: &Value) -> OpsResult<Value> {
    let path = Path::new(req_str(payload, "path")?);
    let value = req_str(payload, "value")?;
    let token = opt_str(payload, "token");
    atomic_write_private_bytes(path, value.as_bytes(), true, token)?;
    Ok(json!({ "ok": true }))
}

pub fn op_private_directory(payload: &Value) -> OpsResult<Value> {
    let path = req_str(payload, "path")?;
    let label = req_str(payload, "label")?;
    let uid = opt_u32(payload, "uid");
    let home = opt_str(payload, "home");
    let resolved = check_existing_private_dir(
        path,
        home,
        uid,
        label,
        Some(&format!("{label} must not be a symlink")),
        Some(&format!("{label} must be a private owner-scoped directory")),
    )?;
    Ok(json!({ "path": resolved.to_string_lossy() }))
}

pub fn op_codex_atif(payload: &Value) -> OpsResult<Value> {
    let instruction = req_str(payload, "instruction")?;
    let projection = payload
        .get("projection")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("missing object 'projection'"))?;
    let binary_sha256 = req_str(payload, "binary_sha256")?;
    let trial_token = req_str(payload, "trial_token")?;
    let codex_version = req_str(payload, "codex_version")?;

    let mut steps: Vec<Value> = vec![json!({
        "step_id": 1,
        "source": "user",
        "message": instruction,
    })];
    if let Some(results) = projection.get("toolResults").and_then(Value::as_array) {
        for (idx, result) in results.iter().enumerate() {
            let tool_index = idx + 1;
            let call_id = result.get("callId").cloned().unwrap_or(Value::Null);
            let tool_name = result.get("toolName").cloned().unwrap_or(Value::Null);
            steps.push(json!({
                "step_id": steps.len() + 1,
                "source": "agent",
                "model_name": "kimi-k3",
                "message": "",
                "llm_call_count": 0,
                "tool_calls": [{
                    "tool_call_id": call_id,
                    "function_name": tool_name,
                    "arguments": {
                        "redacted": true,
                        "item_digest": result.get("itemDigest").cloned().unwrap_or(Value::Null),
                        "sequence": tool_index,
                    },
                }],
                "observation": {
                    "results": [{
                        "source_call_id": call_id,
                        "content": {
                            "redacted": true,
                            "result_digest": result.get("resultDigest").cloned().unwrap_or(Value::Null),
                            "visible_bytes": result.get("visibleBytes").cloned().unwrap_or(Value::Null),
                            "status": result.get("status").cloned().unwrap_or(Value::Null),
                        },
                    }]
                },
            }));
        }
    }
    let agg = projection.get("aggregateUsage").and_then(Value::as_object);
    let prompt_tokens = agg
        .and_then(|u| u.get("prompt_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let completion_tokens = agg
        .and_then(|u| u.get("completion_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let cache_read = agg
        .and_then(|u| u.get("cache_read_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let reasoning = agg
        .and_then(|u| u.get("reasoning_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let rounds_len = projection
        .get("rounds")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let final_output = match projection.get("finalOutput") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    steps.push(json!({
        "step_id": steps.len() + 1,
        "source": "agent",
        "model_name": "kimi-k3",
        "message": final_output,
        "llm_call_count": rounds_len,
        "metrics": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "extra": {
                "cache_read_tokens": cache_read,
                "reasoning_tokens": reasoning,
            },
        },
    }));
    let total_steps = steps.len();
    Ok(json!({
        "schema_version": "ATIF-v1.7",
        "agent": {
            "name": "codex-kimi-guest",
            "version": codex_version,
            "model_name": "kimi-k3",
            "tool_definitions": [],
            "extra": {
                "credential_boundary": "host-loopback-proxy",
                "harness_profile": "codex-kimi",
                "binary_sha256": binary_sha256,
                "trial_token": trial_token,
            },
        },
        "steps": steps,
        "notes": "Raw Codex JSONL is retained separately. Tool arguments/results are digest-only in ATIF; exact provider usage comes from tagged proxy metrics.",
        "final_metrics": {
            "total_prompt_tokens": prompt_tokens,
            "total_completion_tokens": completion_tokens,
            "total_steps": total_steps,
        },
    }))
}

pub fn op_codex_init_validate(payload: &Value) -> OpsResult<Value> {
    if opt_str(payload, "model_name") != Some("kimi-k3") {
        return Err(OpsError::value_error(
            "CodexKimiGuestAgent requires model_name='kimi-k3'",
        ));
    }
    let sha = opt_str(payload, "codex_sha256").unwrap_or("");
    if sha.len() != 64 {
        return Err(OpsError::value_error(
            "CodexKimiGuestAgent requires a pinned Codex SHA-256",
        ));
    }
    let uid = opt_u32(payload, "uid");
    let home = opt_str(payload, "home");
    let metrics_dir = check_existing_private_dir(
        req_str(payload, "proxy_trial_metrics_dir")?,
        home,
        uid,
        "proxy trial metrics directory",
        Some("proxy trial metrics directory must not be a symlink"),
        Some("proxy trial metrics directory must be a private owner-scoped directory"),
    )?;
    let proxy_service = opt_str(payload, "proxy_service_name").unwrap_or("");
    if proxy_service.is_empty() {
        return Err(OpsError::value_error(
            "proxy_service_name must not be empty",
        ));
    }
    let effort = opt_str(payload, "reasoning_effort")
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(
        effort.as_str(),
        "minimal" | "low" | "medium" | "high" | "xhigh"
    ) {
        return Err(OpsError::value_error(
            "reasoning_effort is not supported by Codex",
        ));
    }
    let timeout_sec = opt_i64(payload, "timeout_sec").unwrap_or(0);
    if !(1..=86_400).contains(&timeout_sec) {
        return Err(OpsError::value_error(
            "timeout_sec must be between 1 and 86400",
        ));
    }
    let sandbox = opt_str(payload, "sandbox").unwrap_or("");
    if !matches!(
        sandbox,
        "read-only" | "workspace-write" | "danger-full-access"
    ) {
        return Err(OpsError::value_error(
            "sandbox is not a supported Codex policy",
        ));
    }
    Ok(json!({
        "codex_sha256": sha.to_ascii_lowercase(),
        "proxy_metrics_dir": metrics_dir.to_string_lossy(),
        "reasoning_effort": effort,
        "timeout_sec": timeout_sec,
        "sandbox": sandbox,
    }))
}

pub fn op_codex_guest_commands(payload: &Value) -> OpsResult<Value> {
    let phase = req_str(payload, "phase")?;
    match phase {
        "setup_verify" => {
            let sha = req_str(payload, "binary_sha256")?;
            let guest_binary = format!("{GUEST_ROOT}/codex");
            let cmd = format!(
                "test \"$(sha256sum {} | cut -d ' ' -f 1)\" = {} && chmod 0555 {}",
                shlex_quote(&guest_binary),
                shlex_quote(sha),
                shlex_quote(&guest_binary),
            );
            Ok(json!({ "command": cmd }))
        }
        "run" => {
            let trial_token = req_str(payload, "trial_token")?;
            let mut command: Vec<String> = payload
                .get("command")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let insert_at = command.len().saturating_sub(1);
            command.splice(
                insert_at..insert_at,
                [
                    "--skip-git-repo-check".to_string(),
                    "-c".to_string(),
                    "approval_policy=\"never\"".to_string(),
                ],
            );
            let prefix: String = trial_token.chars().take(20).collect();
            let guest_attempt = format!("{GUEST_ROOT}/{prefix}");
            let guest_prompt = format!("{guest_attempt}/prompt.txt");
            let guest_raw = format!("{guest_attempt}/codex-events.jsonl");
            let guest_stderr = format!("{guest_attempt}/codex-stderr.log");
            let rendered = shlex_join(&command);
            let shell_command = format!(
                "umask 077 && mkdir -p {}/home && {rendered} < {} > {} 2> {}",
                shlex_quote(&guest_attempt),
                shlex_quote(&guest_prompt),
                shlex_quote(&guest_raw),
                shlex_quote(&guest_stderr),
            );
            Ok(json!({
                "guest_attempt": guest_attempt,
                "guest_prompt": guest_prompt,
                "guest_raw": guest_raw,
                "guest_stderr": guest_stderr,
                "shell_command": shell_command,
                "cleanup_command": format!("rm -rf {}", shlex_quote(&guest_attempt)),
                "guest_env": {
                    "CODEX_HOME": format!("{guest_attempt}/home"),
                    "HOME": format!("{guest_attempt}/home"),
                    "LANG": "C",
                    "LC_ALL": "C",
                },
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown codex guest_commands phase: {phase}"
        ))),
    }
}

pub fn op_codex_build_metadata(payload: &Value) -> OpsResult<Value> {
    let stderr_host = Path::new(req_str(payload, "stderr_host")?);
    let stderr_digest = sha256_file(stderr_host)?;
    let started_ns = opt_i64(payload, "agent_run_started_at_unix_ns").unwrap_or(0);
    let completed_ns = opt_i64(payload, "completed_at_unix_ns").unwrap_or(0);
    let wall_ms = ((completed_ns - started_ns) as f64) / 1_000_000.0;
    let exit_code = opt_i64(payload, "exit_code").unwrap_or(-1);

    let mut metadata = Map::new();
    metadata.insert("contractVersion".into(), json!(EVIDENCE_SCHEMA));
    metadata.insert("trialToken".into(), json!(req_str(payload, "trial_token")?));
    metadata.insert("model".into(), json!("kimi-k3"));
    metadata.insert(
        "codexVersion".into(),
        json!(req_str(payload, "codex_version")?),
    );
    metadata.insert(
        "codexBinarySha256".into(),
        json!(req_str(payload, "binary_sha256")?),
    );
    metadata.insert(
        "proxyService".into(),
        json!(req_str(payload, "proxy_service")?),
    );
    metadata.insert("credentialBoundary".into(), json!("host-loopback-proxy"));
    metadata.insert(
        "agentSetupStartedAtUnixNs".into(),
        json!(opt_i64(payload, "setup_started_ns").unwrap_or(0)),
    );
    metadata.insert(
        "agentSetupCompletedAtUnixNs".into(),
        json!(opt_i64(payload, "setup_completed_ns").unwrap_or(0)),
    );
    metadata.insert("agentRunStartedAtUnixNs".into(), json!(started_ns));
    metadata.insert("agentCompletedAtUnixNs".into(), json!(completed_ns));
    metadata.insert("agentRunWallMs".into(), json!(wall_ms));
    metadata.insert(
        "latencyScope".into(),
        json!("agent setup/run timestamps are diagnostic only; release latency uses the outer task-start to oracle-ready interval"),
    );
    metadata.insert("exitCode".into(), json!(exit_code));
    metadata.insert(
        "rawTrajectory".into(),
        json!("codex-kimi-evidence/codex-events.jsonl"),
    );
    metadata.insert(
        "proxyMetrics".into(),
        json!("codex-kimi-evidence/proxy-metrics.jsonl"),
    );
    metadata.insert("stderrDigest".into(), json!(stderr_digest));
    metadata.insert(
        "projectionError".into(),
        json!(opt_str(payload, "projection_error").unwrap_or("")),
    );

    let mut n_input: Option<i64> = None;
    let mut n_output: Option<i64> = None;
    if let Some(proj) = payload.get("projection").and_then(Value::as_object) {
        if let Some(usage) = proj.get("aggregateUsage").and_then(Value::as_object) {
            n_input = usage.get("prompt_tokens").and_then(Value::as_i64);
            n_output = usage.get("completion_tokens").and_then(Value::as_i64);
        }
        let rounds = proj
            .get("rounds")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        metadata.insert("responsesRequests".into(), json!(rounds));
        metadata.insert(
            "finalOutputDigest".into(),
            proj.get("finalOutputDigest")
                .cloned()
                .unwrap_or(Value::Null),
        );
        if let Some(timing) = proj.get("timing").and_then(Value::as_object) {
            metadata.insert(
                "modelMs".into(),
                timing.get("modelMs").cloned().unwrap_or(Value::Null),
            );
            metadata.insert(
                "translationCpuMs".into(),
                timing
                    .get("translationCpuMs")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            metadata.insert(
                "proxyCpuMs".into(),
                timing.get("proxyCpuMs").cloned().unwrap_or(Value::Null),
            );
        }
    }

    Ok(json!({
        "metadata": Value::Object(metadata),
        "n_input_tokens": n_input,
        "n_output_tokens": n_output,
        "wall_ms_finite": wall_ms.is_finite(),
    }))
}
