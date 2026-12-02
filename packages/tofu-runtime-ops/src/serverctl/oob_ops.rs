//! Pure-Rust operations for `oob_repair.py`, `oob_relay.py`, `oob_runtime.py`, and `oob_dispose.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use url::Url;

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, bool_field, f64_field, format_local_hhmm, i64_field, map_io_err,
    opt_str_field, str_field, str_vec_field, to_sorted_json_string,
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub const OP_NAMES: &[&str] = &[
    // oob_repair
    "serverctl_oob_repair_valid_key",
    "serverctl_oob_repair_minimal_env",
    "serverctl_oob_repair_sandbox_argv",
    "serverctl_oob_repair_alive_group",
    "serverctl_oob_repair_build_prompt",
    "serverctl_oob_repair_write_json",
    "serverctl_oob_repair_lease_until",
    "serverctl_oob_repair_escalations",
    "serverctl_oob_repair_claim",
    "serverctl_oob_repair_read_session",
    "serverctl_oob_repair_read_result",
    "serverctl_oob_repair_format_argv",
    "serverctl_oob_repair_finish_record",
    "serverctl_oob_repair_prepare_session",
    // oob_relay
    "serverctl_oob_relay_key_hint",
    "serverctl_oob_relay_api_key_from_secret",
    "serverctl_oob_relay_select_credentials",
    "serverctl_oob_relay_prepare_forward",
    "serverctl_oob_relay_rate_limited",
    // oob_runtime
    "serverctl_oob_runtime_routing_envelope",
    "serverctl_oob_runtime_pinned_argv",
    "serverctl_oob_runtime_opencode_argv",
    // oob_dispose
    "serverctl_oob_dispose_validate_proposal",
    "serverctl_oob_dispose_write_outcome",
];

const SANDBOX_PREFIX: &[&str] = &[
    "unshare",
    "--map-root-user",
    "--net",
    "--pid",
    "--kill-child",
];
const ALLOWED_POST_PATHS: &[&str] = &["/v1/chat/completions", "/v1/openai/native/chat/completions"];
const ALLOWED_GET_PATHS: &[&str] = &["/v1/models", "/v1/openai/native/models"];
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
];
const REPAIR_TOOL_SPECS: &str = "project,read_files,background,todo";
const FORBIDDEN_PREFIXES: &[&str] = &[
    "serverctl_pkg/oob_alert.py",
    "serverctl_pkg/oob_repair.py",
    "serverctl_pkg/oob_relay.py",
    "serverctl_pkg/oob_runtime.py",
    "serverctl_pkg/oob_dispose.py",
    "lib/router/",
    "docs/ROUTER.md",
    "lib/session_control/",
    "lib/turn_initiation",
];

const REPAIR_BOUNDARY: &str = "\
- MAY: read code and logs, edit only this workspace, create and run focused tests there.
- MAY propose (the watcher executes after its own checks): storage_recover.sh,
  serverctl restart through the certification gate, publishing a verified lane,
  reverting a landed fix, re-delivering a steered owner forward, resuming interrupted Workers.
- NEVER: signal the engine or any process but your own children; delete data,
  history or backups; force-push or git_land; change keys, the vault, .env or
  config.json; land or deploy an uncertified engine; compile on the production
  path; touch TofuDB files; send anything to anyone.
- A fix touching the watcher, relay, sandbox, this prompt, authority or the
  notification policy is never published automatically: escalate instead.
- Owner-only: deletes, external sends, secrets, privacy, intent, uncertified compiles.
- Facts only: live probes, log lines and code. Never memory.";

fn key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$").expect("key_re"))
}

fn creator_for_model(model: &str) -> &'static str {
    match model {
        "kimi-k3" | "kimi-k3.1-pro" | "kimi-k3.1-pro-m17" => "moonshot",
        "glm-5.3" | "glm-5.3-flash" => "zhipu",
        "deepseek-v4.1-flash" | "deepseek-v4.1-flash-m17" => "deepseek",
        _ => "moonshot",
    }
}

fn alive_group(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, tail)) = raw.rsplit_once(')') else {
        return false;
    };
    let fields: Vec<&str> = tail.split_whitespace().collect();
    fields.len() >= 3 && !matches!(fields[0], "Z" | "X") && fields[2] == pid.to_string()
}

fn lease_until(handoff: &Path, key: &str) -> f64 {
    let Ok(raw) = fs::read_to_string(handoff.join(format!("{key}.lease"))) else {
        return 0.0;
    };
    let Ok(rec) = serde_json::from_str::<Value>(&raw) else {
        return 0.0;
    };
    if rec.get("fingerprint").and_then(Value::as_str) == Some(key) {
        f64_field(&rec, "staleAfter", 0.0)
    } else {
        0.0
    }
}

fn rate_limited(status: i64, payload: &str) -> bool {
    if status == 429 {
        return true;
    }
    for line in payload.lines() {
        let text = line
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or_else(|| line.trim());
        if !text.contains("429") && !text.contains("rate_limit") {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let Some(error) = event.get("error").and_then(Value::as_object) else {
            continue;
        };
        let code_is_429 = error
            .get("code")
            .is_some_and(|v| v.as_i64() == Some(429) || v.as_str() == Some("429"));
        let status_is_429 = error
            .get("status")
            .is_some_and(|v| v.as_i64() == Some(429) || v.as_str() == Some("429"));
        let type_rl = error
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("rate_limit"));
        if code_is_429 || status_is_429 || type_rl {
            return true;
        }
    }
    false
}

fn api_key_from_secret(secret: Option<&str>) -> Option<String> {
    let raw = secret?;
    if raw.is_empty() {
        return None;
    }
    let val = if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        map.get("api_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        raw.to_owned()
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn key_hint(secret: Option<&str>) -> String {
    match secret {
        Some(s) if !s.is_empty() => {
            let chars: Vec<char> = s.chars().collect();
            let start = chars.len().saturating_sub(4);
            let tail: String = chars[start..].iter().collect();
            format!("\u{2026}{tail}")
        }
        _ => String::new(),
    }
}

fn routing_envelope(base_url: &str, model: &str, hint: &str, protocol: &str) -> Value {
    let creator_id = creator_for_model(model);
    let model_ref = json!({"creator_id": creator_id, "model_id": model});
    let provider_id = "sankuai";
    let access_id = format!("{provider_id}-access");
    let connection_id = format!("{provider_id}-connection");
    let secret_reference = format!("{provider_id}-secret");
    let offering_id = format!("{provider_id}-offering");
    let capabilities = json!(["text", "thinking", "tools"]);
    json!({
        "model_routing": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 0,
            "creators": [{"creator_id": creator_id, "name": creator_id}],
            "models": [{
                "creator_id": creator_id, "model_id": model, "display_name": model,
                "capabilities": capabilities, "context_window": 262144, "quality_rank": 10,
            }],
            "providers": [{"provider_id": provider_id, "name": provider_id, "scope": "owner"}],
            "provider_accesses": [{
                "provider_access_id": access_id, "provider_id": provider_id,
                "enabled": true, "quota_policy": {},
            }],
            "connections": [{
                "connection_id": connection_id, "provider_access_id": access_id,
                "base_url": base_url.trim_end_matches('/'), "protocol": protocol,
                "enabled": true, "priority": 0, "extra_headers": {},
                "inference_profile": {"features": {"cache_affinity_mt_session_id": "supported"}},
            }],
            "credentials": [{
                "credential_id": format!("{provider_id}-credential"),
                "provider_access_id": access_id,
                "kind": "api_key",
                "secret_reference": secret_reference,
                "key_hint": hint,
                "enabled": true,
                "authorization": {"connection_ids": [connection_id], "models": [model_ref]},
                "quota_policy": {},
            }],
            "offerings": [{
                "offering_id": offering_id, "provider_access_id": access_id,
                "identity_state": "confirmed", "model": model_ref, "enabled": true,
                "capabilities": capabilities, "context_window": 262144, "priority": 0,
            }],
            "deployments": [{
                "deployment_id": format!("{provider_id}-deployment"),
                "offering_id": offering_id, "connection_id": connection_id,
                "wire_model_id": model, "enabled": true,
                "identity_confidence": "high", "probe_status": "passed", "priority": 0,
            }],
        },
        "model": model_ref,
        "routing": {"preferred_provider_id": provider_id},
        "credential_secrets": {secret_reference: "relay-held"},
    })
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_oob_repair_valid_key" => {
            let key = opt_str_field(payload, "key").unwrap_or("");
            Ok(Value::Bool(key_re().is_match(key)))
        }
        "serverctl_oob_repair_minimal_env" => {
            let session_dir = str_field(payload, "session_dir")?;
            let workspace = str_field(payload, "workspace")?;
            let defpath = opt_str_field(payload, "defpath").unwrap_or("/bin:/usr/bin");
            Ok(json!({
                "HOME": session_dir,
                "PATH": defpath,
                "TMPDIR": session_dir,
                "LANG": "C.UTF-8",
                "PWD": workspace,
                "GIT_CEILING_DIRECTORIES": workspace,
                "GIT_SSH_COMMAND": "/bin/false",
                "GIT_ALLOW_PROTOCOL": "file",
                "GIT_TERMINAL_PROMPT": "0",
            }))
        }
        "serverctl_oob_repair_sandbox_argv" => {
            let argv = str_vec_field(payload, "argv");
            let mut out: Vec<String> = SANDBOX_PREFIX.iter().map(|s| (*s).to_owned()).collect();
            out.push("--".to_owned());
            out.extend(argv);
            Ok(json!(out))
        }
        "serverctl_oob_repair_alive_group" => {
            Ok(Value::Bool(alive_group(i64_field(payload, "pid", 0))))
        }
        "serverctl_oob_repair_build_prompt" => {
            let key = str_field(payload, "key")?;
            let detail = payload.get("detail").unwrap_or(&Value::Null);
            let workspace = str_field(payload, "workspace")?;
            let output = str_field(payload, "output")?;
            let pretty_detail = to_sorted_json_string(detail, Some(1))?;
            let text = format!(
                "You are Tofu's out-of-band repair session for one incident. You run without TofuDB and without\n\
the Tofu application: it may be down. Diagnose the incident from the evidence, then fix it.\n\n\
Incident key: {key}\n\
Incident record:\n{pretty_detail}\n\n\
Your workspace (the only place you may edit): {workspace}\n\
Steps:\n\
1. Reproduce the incident with one failing spec on the base before fixing it.\n\
2. Fix the smallest owning module. Do not change public contracts.\n\
3. Run that spec, then the neighbouring specs, with the workspace venv.\n\
4. Commit in this workspace with a message naming the incident.\n\
5. If you cannot fix it, say what blocks you and what you need.\n\n\
Boundary:\n{REPAIR_BOUNDARY}\n\n\
Result: write one JSON object to {output} with keys ok (bool), cause, actions (the proposals for\n\
the launcher, in order), tests (what you ran and its outcome) and rollback (how to undo your fix).\n"
            );
            Ok(Value::String(text))
        }
        "serverctl_oob_repair_write_json" => {
            let path = Path::new(str_field(payload, "path")?);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let encoded = to_sorted_json_string(record, Some(1))?;
            atomic_write_bytes(path, encoded.as_bytes(), None, false)?;
            Ok(Value::Null)
        }
        "serverctl_oob_repair_lease_until" => {
            let handoff = Path::new(str_field(payload, "handoff")?);
            let key = str_field(payload, "key")?;
            let until = lease_until(handoff, key);
            let now = f64_field(payload, "now", 0.0);
            let refusal = if until > now {
                format!("in-platform lease live until {}", format_local_hhmm(until))
            } else {
                String::new()
            };
            Ok(json!({"until": until, "refusal": refusal}))
        }
        "serverctl_oob_repair_escalations" => {
            let root = Path::new(str_field(payload, "root")?);
            let handoff = Path::new(str_field(payload, "handoff")?);
            let now = f64_field(payload, "now", 0.0);
            let unclaimed_only = bool_field(payload, "unclaimed_only", false);
            let Ok(entries) = fs::read_dir(handoff) else {
                return Ok(json!([]));
            };
            let mut paths: Vec<_> = entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".escalate.json"))
                .map(|e| e.path())
                .collect();
            paths.sort();
            let mut found = Vec::new();
            for p in paths {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let key = &name[..name.len() - ".escalate.json".len()];
                if !key_re().is_match(key) {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(Value::Object(mut detail)) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if detail.get("fingerprint").and_then(Value::as_str) != Some(key)
                    || lease_until(handoff, key) > now
                {
                    continue;
                }
                if unclaimed_only
                    && (root.join(key).join("claim.json").exists()
                        || handoff.join(format!("oob-{key}.claim")).exists())
                {
                    continue;
                }
                detail.insert("fingerprint".into(), Value::String(key.to_owned()));
                found.push(Value::Object(detail));
            }
            Ok(Value::Array(found))
        }
        "serverctl_oob_repair_claim" => {
            let root = Path::new(str_field(payload, "root")?);
            let handoff = Path::new(str_field(payload, "handoff")?);
            let key = str_field(payload, "key")?;
            let now = f64_field(payload, "now", 0.0);
            let detail = payload.get("detail").cloned().unwrap_or_else(|| json!({}));
            let dir = root.join(key);
            fs::create_dir_all(&dir).map_err(|e| map_io_err(&e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
            let claim_path = dir.join("claim.json");
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = match opts.open(&claim_path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(Value::Null);
                }
                Err(e) => return Err(map_io_err(&e)),
            };
            let body = serde_json::to_string(&json!({"key": key, "at": now, "detail": detail}))
                .unwrap_or_else(|_| "{}".to_owned());
            file.write_all(body.as_bytes())
                .map_err(|e| map_io_err(&e))?;
            let hint_json = to_sorted_json_string(
                &json!({"key": key, "at": now, "layer": "out-of-band"}),
                Some(1),
            )?;
            let _ = atomic_write_bytes(
                &handoff.join(format!("oob-{key}.claim")),
                hint_json.as_bytes(),
                None,
                false,
            );
            Ok(Value::String(dir.to_string_lossy().into_owned()))
        }
        "serverctl_oob_repair_read_session" => {
            let dir = Path::new(str_field(payload, "directory")?);
            let key = str_field(payload, "key")?;
            let status = str_field(payload, "status")?;
            let mut saved = fs::read_to_string(dir.join("session.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            saved.insert("key".into(), Value::String(key.to_owned()));
            saved.insert(
                "directory".into(),
                Value::String(dir.to_string_lossy().into_owned()),
            );
            saved.insert("status".into(), Value::String(status.to_owned()));
            Ok(Value::Object(saved))
        }
        "serverctl_oob_repair_read_result" => {
            let dir = Path::new(str_field(payload, "directory")?);
            let val = fs::read_to_string(dir.join("result.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or(Value::Null);
            Ok(val)
        }
        "serverctl_oob_repair_format_argv" => {
            let harness = str_vec_field(payload, "harness");
            let prompt = str_field(payload, "prompt")?;
            let output = str_field(payload, "output")?;
            let session = str_field(payload, "session")?;
            let workspace = str_field(payload, "workspace")?;
            let routing = str_field(payload, "routing")?;
            let argv: Vec<String> = harness
                .into_iter()
                .map(|part| {
                    part.replace("{prompt}", prompt)
                        .replace("{output}", output)
                        .replace("{session}", session)
                        .replace("{workspace}", workspace)
                        .replace("{routing}", routing)
                })
                .collect();
            Ok(json!(argv))
        }
        "serverctl_oob_repair_finish_record" => {
            let dir = Path::new(str_field(payload, "directory")?);
            let mut rec = payload
                .get("record")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            rec.insert(
                "status".into(),
                Value::String(str_field(payload, "status")?.to_owned()),
            );
            rec.insert(
                "reason".into(),
                Value::String(str_field(payload, "reason")?.to_owned()),
            );
            rec.insert(
                "finishedAt".into(),
                json!(f64_field(payload, "finished_at", 0.0)),
            );
            rec.insert(
                "exitCode".into(),
                payload.get("exit_code").cloned().unwrap_or(Value::Null),
            );
            if let Some(res) = fs::read_to_string(dir.join("result.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            {
                rec.insert("result".into(), res);
            }
            let out = Value::Object(rec);
            let enc = to_sorted_json_string(&out, Some(1))?;
            atomic_write_bytes(
                &dir.join("outcome.json"),
                enc.as_bytes(),
                Some(0o600),
                false,
            )?;
            Ok(out)
        }
        "serverctl_oob_repair_prepare_session" => {
            let dir = Path::new(str_field(payload, "directory")?);
            let key = str_field(payload, "key")?;
            let detail = payload.get("detail").unwrap_or(&Value::Null);
            let workspace = str_field(payload, "workspace")?;
            let harness = str_vec_field(payload, "harness");
            let defpath = opt_str_field(payload, "defpath").unwrap_or("/bin:/usr/bin");
            let prompt_p = dir.join("prompt.md");
            let output_p = dir.join("result.json");
            let routing_p = dir.join("routing.json");
            let prompt_str = dispatch(
                "serverctl_oob_repair_build_prompt",
                &json!({
                    "key": key,
                    "detail": detail,
                    "workspace": workspace,
                    "output": output_p.to_string_lossy().into_owned(),
                }),
            )?
            .as_str()
            .unwrap_or("")
            .to_owned();
            fs::write(&prompt_p, prompt_str.as_bytes()).map_err(|e| map_io_err(&e))?;
            let model = opt_str_field(payload, "model").filter(|s| !s.is_empty());
            let routing = dispatch(
                "serverctl_oob_runtime_routing_envelope",
                &match model {
                    Some(m) => json!({"model": m}),
                    None => json!({}),
                },
            )?;
            let enc = to_sorted_json_string(&routing, Some(1))?;
            atomic_write_bytes(&routing_p, enc.as_bytes(), Some(0o600), false)?;
            let argv = dispatch(
                "serverctl_oob_repair_format_argv",
                &json!({
                    "harness": harness,
                    "prompt": prompt_p.to_string_lossy().into_owned(),
                    "output": output_p.to_string_lossy().into_owned(),
                    "session": dir.to_string_lossy().into_owned(),
                    "workspace": workspace,
                    "routing": routing_p.to_string_lossy().into_owned(),
                }),
            )?;
            let env = dispatch(
                "serverctl_oob_repair_minimal_env",
                &json!({
                    "session_dir": dir.to_string_lossy().into_owned(),
                    "workspace": workspace,
                    "defpath": defpath,
                }),
            )?;
            Ok(json!({"argv": argv, "env": env}))
        }
        "serverctl_oob_relay_key_hint" => {
            Ok(Value::String(key_hint(opt_str_field(payload, "secret"))))
        }
        "serverctl_oob_relay_api_key_from_secret" => Ok(
            match api_key_from_secret(opt_str_field(payload, "secret")) {
                Some(k) => Value::String(k),
                None => Value::Null,
            },
        ),
        "serverctl_oob_relay_select_credentials" => {
            let provider = str_field(payload, "provider")?;
            let body = payload.get("body").unwrap_or(&Value::Null);
            let doc = body
                .get("data")
                .and_then(|d| d.get("model_routing"))
                .unwrap_or(&Value::Null);
            let accesses: BTreeSet<&str> = doc
                .get("provider_accesses")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider))
                        .filter_map(|a| a.get("provider_access_id").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let ids: Vec<String> = doc
                .get("credentials")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|c| {
                            c.get("provider_access_id")
                                .and_then(Value::as_str)
                                .is_some_and(|pa| accesses.contains(pa))
                                && c.get("kind").and_then(Value::as_str) == Some("api_key")
                                && c.get("enabled").and_then(Value::as_bool) == Some(true)
                        })
                        .filter_map(|c| c.get("credential_id").and_then(Value::as_str))
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({"credential_ids": ids}))
        }
        "serverctl_oob_relay_prepare_forward" => {
            let method = str_field(payload, "method")?;
            let raw_path = str_field(payload, "path")?;
            let stopped = opt_str_field(payload, "stopped").unwrap_or("");
            if !stopped.is_empty() {
                return Ok(
                    json!({"error_status": 503, "error_message": format!("relay stopped: {stopped}")}),
                );
            }
            let path = raw_path.split('?').next().unwrap_or(raw_path);
            let allowed = if method == "GET" {
                ALLOWED_GET_PATHS.contains(&path)
            } else {
                ALLOWED_POST_PATHS.contains(&path)
            };
            if !allowed {
                return Ok(
                    json!({"error_status": 404, "error_message": "not an allowed relay path"}),
                );
            }
            let secret = opt_str_field(payload, "secret").unwrap_or("");
            if secret.is_empty() {
                return Ok(
                    json!({"error_status": 503, "error_message": "no project model credential available"}),
                );
            }
            let upstream = str_field(payload, "upstream_base")?;
            let parsed = Url::parse(upstream)
                .map_err(|e| OpsError::value_error(format!("invalid upstream_base: {e}")))?;
            let body_len = i64_field(payload, "body_len", 0);
            let mut headers: BTreeMap<String, String> = BTreeMap::new();
            if let Some(arr) = payload.get("headers").and_then(Value::as_array) {
                for item in arr {
                    if let Some(pair) = item.as_array() {
                        if let (Some(k), Some(v)) = (
                            pair.first().and_then(Value::as_str),
                            pair.get(1).and_then(Value::as_str),
                        ) {
                            let low = k.to_ascii_lowercase();
                            if !HOP_BY_HOP.contains(&low.as_str()) && low != "authorization" {
                                headers.insert(k.to_owned(), v.to_owned());
                            }
                        }
                    }
                }
            }
            headers.insert("Authorization".into(), format!("Bearer {secret}"));
            headers.insert("Content-Length".into(), body_len.to_string());
            let upstream_path = format!("{}{path}", parsed.path().trim_end_matches('/'));
            Ok(json!({
                "error_status": Value::Null,
                "scheme": parsed.scheme(),
                "hostname": parsed.host_str().unwrap_or(""),
                "port": parsed.port(),
                "upstream_path": upstream_path,
                "headers": headers,
            }))
        }
        "serverctl_oob_relay_rate_limited" => {
            let status = i64_field(payload, "status", 0);
            let text = opt_str_field(payload, "payload").unwrap_or("");
            Ok(Value::Bool(rate_limited(status, text)))
        }
        "serverctl_oob_runtime_routing_envelope" => Ok(routing_envelope(
            opt_str_field(payload, "base_url").unwrap_or("http://127.0.0.1/v1/openai/native"),
            opt_str_field(payload, "model").unwrap_or("kimi-k3.1-pro-m17"),
            opt_str_field(payload, "key_hint").unwrap_or("configured"),
            opt_str_field(payload, "protocol").unwrap_or("openai"),
        )),
        "serverctl_oob_runtime_pinned_argv" => Ok(json!([
            str_field(payload, "python")?,
            "-I",
            "-m",
            "tofu_agent",
            "--env-file",
            "/dev/null",
            "run",
            "--task-file",
            str_field(payload, "prompt")?,
            "--output",
            str_field(payload, "output")?,
            "--cwd",
            str_field(payload, "workspace")?,
            "--model-routing-file",
            str_field(payload, "routing")?,
            "--tools",
            "",
            "--tool-specs",
            REPAIR_TOOL_SPECS,
            "--trajectory",
            "atif",
        ])),
        "serverctl_oob_runtime_opencode_argv" => {
            let output = Path::new(str_field(payload, "output")?);
            let title = output
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(json!([
                str_field(payload, "binary")?,
                "run",
                "--standalone",
                "--archived",
                "--format",
                "json",
                "--agent",
                "tofu-recovery",
                "--title",
                title,
                "--file",
                str_field(payload, "prompt")?,
            ]))
        }
        "serverctl_oob_dispose_validate_proposal" => {
            let proposal = payload.get("proposal").unwrap_or(&Value::Null);
            let kind = proposal.get("kind").and_then(Value::as_str);
            if kind == Some("storage_recover") {
                return Ok(json!({"action": "storage_recover"}));
            }
            if kind != Some("code_fix") {
                let kind_repr = match proposal.get("kind") {
                    None | Some(Value::Null) => "None".to_owned(),
                    Some(Value::String(s)) => format!("'{s}'"),
                    Some(other) => other.to_string(),
                };
                return Ok(json!({
                    "action": "reject",
                    "reason": format!("unknown action kind: {kind_repr}"),
                }));
            }
            if let Some(touches) = proposal.get("touches").and_then(Value::as_array) {
                for p in touches {
                    let s = match p {
                        Value::String(st) => st.clone(),
                        other => other.to_string(),
                    };
                    if FORBIDDEN_PREFIXES.iter().any(|pfx| s.starts_with(pfx)) {
                        return Ok(json!({
                            "action": "reject",
                            "reason": format!("self-repair boundary: {s} may not be fixed automatically"),
                        }));
                    }
                }
            }
            Ok(json!({"action": "code_fix"}))
        }
        "serverctl_oob_dispose_write_outcome" => {
            let session_dir = opt_str_field(payload, "session_dir").filter(|s| !s.is_empty());
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            if let Some(dir_str) = session_dir {
                let dir = Path::new(dir_str);
                fs::create_dir_all(dir).map_err(|e| map_io_err(&e))?;
                let encoded = to_sorted_json_string(outcome, Some(1))?;
                fs::write(dir.join("dispose-outcome.json"), encoded.as_bytes())
                    .map_err(|e| map_io_err(&e))?;
            }
            Ok(outcome.clone())
        }
        _ => Err(OpsError::value_error(format!("unknown oob_ops op: {op}"))),
    }
}
