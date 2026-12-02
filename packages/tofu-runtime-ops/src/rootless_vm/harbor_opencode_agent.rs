//! OpenCode guest agent validation, ATIF builder, commands, and metadata (`rootless_vm/harbor_opencode_agent.py`).

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    check_existing_private_dir, opt_f64, opt_i64, opt_str, opt_u32, req_str, sha256_file,
    shlex_quote,
};

const GUEST_ROOT: &str = "/var/tmp/tofu-opencode";
const EVIDENCE_SCHEMA: &str = "tofu-opencode-guest-evidence/v1";

pub fn op_opencode_atif(payload: &Value) -> OpsResult<Value> {
    let instruction = req_str(payload, "instruction")?;
    let projection = payload
        .get("projection")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("missing object 'projection'"))?;
    let binary_sha256 = req_str(payload, "binary_sha256")?;
    let trial_token = req_str(payload, "trial_token")?;
    let model = req_str(payload, "model")?;
    let opencode_version = req_str(payload, "opencode_version")?;
    let provider_npm_version = req_str(payload, "provider_npm_version")?;
    let trial_identity_field = req_str(payload, "trial_identity_field")?;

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
                "model_name": model,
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
        "model_name": model,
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
    let mut extra = Map::new();
    extra.insert("credential_boundary".into(), json!("host-loopback-proxy"));
    extra.insert("harness_profile".into(), json!("opencode"));
    extra.insert("binary_sha256".into(), json!(binary_sha256));
    extra.insert("provider_npm_version".into(), json!(provider_npm_version));
    extra.insert(trial_identity_field.to_string(), json!(trial_token));

    Ok(json!({
        "schema_version": "ATIF-v1.7",
        "agent": {
            "name": "opencode-guest",
            "version": opencode_version,
            "model_name": model,
            "tool_definitions": [],
            "extra": Value::Object(extra),
        },
        "steps": steps,
        "notes": "Raw OpenCode JSON events are retained separately. Tool arguments/results are digest-only in ATIF; exact provider usage comes from tagged proxy metrics.",
        "final_metrics": {
            "total_prompt_tokens": prompt_tokens,
            "total_completion_tokens": completion_tokens,
            "total_steps": total_steps,
        },
    }))
}

pub fn op_opencode_init_validate(payload: &Value) -> OpsResult<Value> {
    let model = opt_str(payload, "model").unwrap_or("");
    let model_name = opt_str(payload, "model_name");
    if model.is_empty() || model_name != Some(model) {
        return Err(OpsError::value_error(
            "OpenCodeGuestAgent requires model_name to equal its pinned model",
        ));
    }
    let sha = opt_str(payload, "opencode_sha256").unwrap_or("");
    if sha.len() != 64 {
        return Err(OpsError::value_error(
            "OpenCodeGuestAgent requires a pinned OpenCode SHA-256",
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
    let ctx_tokens = opt_i64(payload, "context_tokens");
    let out_tokens = opt_i64(payload, "output_tokens");
    match (ctx_tokens, out_tokens) {
        (Some(c), Some(o)) if o >= 1 && o < c && c <= 2_000_000 => {}
        _ => return Err(OpsError::value_error("invalid explicit model token limits")),
    }
    let timeout_sec = opt_i64(payload, "timeout_sec").unwrap_or(0);
    if !(1..=86_400).contains(&timeout_sec) {
        return Err(OpsError::value_error(
            "timeout_sec must be between 1 and 86400",
        ));
    }
    let settle = opt_f64(payload, "proxy_metrics_settle_timeout_sec").unwrap_or(0.0);
    if !(1.0..=600.0).contains(&settle) {
        return Err(OpsError::value_error(
            "proxy_metrics_settle_timeout_sec must be between 1 and 600",
        ));
    }
    Ok(json!({
        "opencode_sha256": sha.to_ascii_lowercase(),
        "proxy_metrics_dir": metrics_dir.to_string_lossy(),
        "context_tokens": ctx_tokens.unwrap(),
        "output_tokens": out_tokens.unwrap(),
        "timeout_sec": timeout_sec,
        "proxy_metrics_settle_timeout_sec": settle,
    }))
}

pub fn op_opencode_guest_commands(payload: &Value) -> OpsResult<Value> {
    let phase = req_str(payload, "phase")?;
    match phase {
        "setup_verify" => {
            let binary_sha = req_str(payload, "binary_sha256")?;
            let guest_binary = format!("{GUEST_ROOT}/opencode");
            let guest_seed = format!("{GUEST_ROOT}/provider-cache.tar.gz");
            let guest_cache = format!("{GUEST_ROOT}/cache/opencode");
            let cmd = [
                format!(
                    "test \"$(sha256sum {} | cut -d ' ' -f 1)\" = {}",
                    shlex_quote(&guest_binary),
                    shlex_quote(binary_sha)
                ),
                format!("chmod 0555 {}", shlex_quote(&guest_binary)),
                format!("mkdir -p {}", shlex_quote(&guest_cache)),
                format!(
                    "tar -xzf {} -C {}",
                    shlex_quote(&guest_seed),
                    shlex_quote(&guest_cache)
                ),
                format!(
                    "test -f {}/node_modules/@ai-sdk/openai-compatible/package.json",
                    shlex_quote(&guest_cache)
                ),
                format!("rm -f {}", shlex_quote(&guest_seed)),
            ]
            .join(" && ");
            Ok(json!({ "command": cmd }))
        }
        "run" => {
            let trial_token = req_str(payload, "trial_token")?;
            let run_program = req_str(payload, "run_program")?;
            let prefix: String = trial_token.chars().take(20).collect();
            let guest_attempt = format!("{GUEST_ROOT}/{prefix}");
            let guest_config_path = format!("{guest_attempt}/opencode.json");
            let guest_raw = format!("{guest_attempt}/opencode-events.jsonl");
            let guest_stderr = format!("{guest_attempt}/opencode-stderr.log");
            let shell_command = format!(
                "umask 077 && mkdir -p {} && {run_program}",
                shlex_quote(&guest_attempt)
            );
            Ok(json!({
                "guest_attempt": guest_attempt,
                "guest_prompt": format!("{guest_attempt}/prompt.txt"),
                "guest_config": guest_config_path,
                "guest_raw": guest_raw,
                "guest_stderr": guest_stderr,
                "shell_command": shell_command,
                "cleanup_command": format!("rm -rf {}", shlex_quote(&guest_attempt)),
                "guest_env": {
                    "HOME": format!("{guest_attempt}/home"),
                    "XDG_CONFIG_HOME": format!("{guest_attempt}/config"),
                    "XDG_DATA_HOME": format!("{guest_attempt}/data"),
                    "XDG_STATE_HOME": format!("{guest_attempt}/state"),
                    "XDG_CACHE_HOME": format!("{GUEST_ROOT}/cache"),
                    "OPENCODE_CONFIG": guest_config_path,
                    "LANG": "C",
                    "LC_ALL": "C",
                },
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown opencode guest_commands phase: {phase}"
        ))),
    }
}

pub fn op_opencode_build_metadata(payload: &Value) -> OpsResult<Value> {
    let stderr_host = Path::new(req_str(payload, "stderr_host")?);
    let stderr_digest = sha256_file(stderr_host)?;
    let started_ns = opt_i64(payload, "agent_run_started_at_unix_ns").unwrap_or(0);
    let completed_ns = opt_i64(payload, "completed_at_unix_ns").unwrap_or(0);
    let wall_ms = ((completed_ns - started_ns) as f64) / 1_000_000.0;
    let exit_code = opt_i64(payload, "exit_code").unwrap_or(-1);

    let mut metadata = Map::new();
    metadata.insert("contractVersion".into(), json!(EVIDENCE_SCHEMA));
    metadata.insert("trialToken".into(), json!(req_str(payload, "trial_token")?));
    metadata.insert("model".into(), json!(req_str(payload, "model")?));
    metadata.insert(
        "opencodeVersion".into(),
        json!(req_str(payload, "opencode_version")?),
    );
    metadata.insert(
        "opencodeBinarySha256".into(),
        json!(req_str(payload, "binary_sha256")?),
    );
    metadata.insert(
        "providerNpmVersion".into(),
        json!(req_str(payload, "provider_npm_version")?),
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
        json!("opencode-evidence/opencode-events.jsonl"),
    );
    metadata.insert(
        "proxyMetrics".into(),
        json!("opencode-evidence/proxy-metrics.jsonl"),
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
        metadata.insert("chatCompletions".into(), json!(rounds));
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
