//! Unified `tofu conv` CLI for first-class multi-conversation supervision.
//!
//! Talks directly to the contracted API v4 supervision surface over loopback
//! HTTP/SSE, reusing the same project/port/token authority resolution as
//! `tofu ctl` and `tofu inspect-conversation`:
//!
//! - `tofu conv snapshot` — batch high-SNR state snapshot (zero N+1)
//! - `tofu conv list`     — compact list alias of `snapshot`
//! - `tofu conv tail <ID>` — recent turns, tool summaries, blocking point, pending questions
//! - `tofu conv create`   — create and optionally start executing a new conversation
//! - `tofu conv send <ID> <MSG>`    — follow-up intervention
//! - `tofu conv steer <ID> <MSG>`   — live mid-turn steer intervention
//! - `tofu conv answer <ID> <ANS>`  — zero-friction direct answer to pending question & resume
//! - `tofu conv resume <ID>`        — revive stalled/stopped conversation
//! - `tofu conv stop <ID>`          — stop/abort active execution
//! - `tofu conv watch`              — real-time zero-polling SSE state transition stream

use crate::http_client::{self, percent_encode};
use crate::login_url;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use tofu_manager::datapaths;
use tofu_manager::envpolicy;
use tofu_manager::json::python_pretty;
use tofu_manager::resource_policy;

const DEFAULT_API_PORT: u16 = 15000;
const DEFAULT_TIMEOUT_SECS: f64 = 60.0;

#[derive(Clone, Debug)]
struct ConvCliConfig {
    project: PathBuf,
    api_url: Option<String>,
    api_token_env: Option<String>,
    caller_conv_id: Option<String>,
    timeout_secs: f64,
    json: bool,
}

impl ConvCliConfig {
    fn from_environment() -> Self {
        let api_url = std::env::var("TOFU_API_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let caller_conv_id = std::env::var("TOFU_CONVERSATION_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            project: crate::resolve_project_root(None),
            api_url,
            api_token_env: None,
            caller_conv_id,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            json: false,
        }
    }

    fn resolve_origin(&self) -> Result<(String, u16, PathBuf), String> {
        let project = std::fs::canonicalize(&self.project).unwrap_or_else(|_| self.project.clone());
        let mut env = resource_policy::read_project_dotenv(&project);
        for (k, v) in envpolicy::process_environment() {
            env.insert(k, v);
        }
        let data_dir = datapaths::runtime_base(&project, &env).join("data");
        let raw_origin = if let Some(ref url) = self.api_url {
            url.clone()
        } else {
            let port = env
                .get("PORT")
                .and_then(|p| envpolicy::valid_port(p))
                .unwrap_or(DEFAULT_API_PORT);
            format!("http://127.0.0.1:{port}")
        };
        let (host, port) = parse_http_origin(&raw_origin)?;
        Ok((host, port, data_dir))
    }

    fn build_headers(&self, host: &str, data_dir: &std::path::Path) -> Vec<(&'static str, String)> {
        let mut headers = Vec::new();
        let token = self
            .api_token_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .or_else(|| std::env::var("TOFU_API_TOKEN").ok())
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if login_url::is_loopback_host(host) {
                    login_url::read_first_run_token(data_dir)
                        .ok()
                        .map(|(tok, _)| tok)
                } else {
                    None
                }
            });
        if let Some(tok) = token {
            headers.push(("Authorization", format!("Bearer {tok}")));
        }
        if let Some(ref caller) = self.caller_conv_id {
            headers.push(("X-Tofu-Caller-Conversation-Id", caller.clone()));
        }
        headers
    }
}

fn parse_http_origin(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return Err("--api-url must be an http:// origin (e.g. http://127.0.0.1:15000)".into());
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("--api-url is missing host".into());
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| "--api-url has invalid IPv6 host".to_owned())?;
        let port = tail
            .strip_prefix(':')
            .filter(|p| !p.is_empty())
            .map(|p| {
                p.parse::<u16>()
                    .map_err(|_| "--api-url has invalid port".to_owned())
            })
            .transpose()?
            .unwrap_or(80);
        Ok((format!("[{host}]"), port))
    } else if let Some((host, port_s)) = authority.rsplit_once(':') {
        let port = port_s
            .parse::<u16>()
            .map_err(|_| "--api-url has invalid port".to_owned())?;
        Ok((host.to_owned(), port))
    } else {
        Ok((authority.to_owned(), 80))
    }
}

fn print_usage() {
    println!(
        "\
Usage: tofu conv [GLOBAL_OPTIONS] <ACTION> [ACTION_OPTIONS]

Actions:
  snapshot             Batch snapshot of owned conversations (state, pending questions, state_sig)
  list                 Compact alias of `snapshot`
  tail <CONV_ID>       Read recent turns, tool summaries, blocking point, and pending questions
  create               Create a new conversation (and optionally start its first turn)
  send <CONV_ID> <MSG> Send a follow_up message to a conversation
  steer <CONV_ID> <MSG> Send a live mid-turn steer to a running conversation
  answer <CONV_ID> <ANS> Directly answer a pending ask_human/decision question and resume
  resume <CONV_ID>     Revive a stalled or stopped conversation
  stop <CONV_ID>       Stop/abort active execution of a conversation
  watch                Stream real-time conversation state transitions over SSE (zero polling)

Global options (accepted before or after <ACTION>):
  --api-url URL            API origin (default: TOFU_API_URL or http://127.0.0.1:$PORT)
  --api-token-env NAME     Env var holding Bearer token (default: TOFU_API_TOKEN or local first-run token)
  --project PATH           Project checkout root (default: auto-detected)
  --caller-conv-id ID      Optional caller conversation ID for audit & anti-cycle checks
  --timeout SECONDS        Request timeout in seconds (default: 60)
  --json                   Emit machine-readable JSON output
  -h, --help               Show this help"
    );
}

fn unwrap_v4_data(value: &Value) -> &Value {
    value.get("data").unwrap_or(value)
}

fn emit_api_error(json_mode: bool, status: u16, body: &Value) -> i32 {
    if json_mode {
        println!(
            "{}",
            python_pretty(&json!({
                "ok": false,
                "httpStatus": status,
                "error": body,
            }))
        );
    } else {
        let code = body
            .get("code")
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("request_failed");
        let detail = body
            .get("detail")
            .or_else(|| body.get("message"))
            .or_else(|| body.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if detail.is_empty() {
            eprintln!("error: HTTP {status} ({code})");
        } else {
            eprintln!("error: HTTP {status} ({code}): {detail}");
        }
    }
    1
}

/// Entrypoint for `tofu conv ...`.
pub fn run(args: &[String]) -> i32 {
    if args.is_empty()
        || matches!(
            args.first().map(String::as_str),
            Some("-h" | "--help" | "help")
        )
    {
        print_usage();
        return 0;
    }

    let mut cfg = ConvCliConfig::from_environment();
    let mut action: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--json" => {
                cfg.json = true;
                i += 1;
            }
            "--api-url" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --api-url requires a URL");
                    return 2;
                };
                cfg.api_url = Some(v.clone());
                i += 2;
            }
            s if s.starts_with("--api-url=") => {
                cfg.api_url = Some(s["--api-url=".len()..].to_owned());
                i += 1;
            }
            "--api-token-env" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --api-token-env requires a variable name");
                    return 2;
                };
                cfg.api_token_env = Some(v.clone());
                i += 2;
            }
            s if s.starts_with("--api-token-env=") => {
                cfg.api_token_env = Some(s["--api-token-env=".len()..].to_owned());
                i += 1;
            }
            "--project" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                cfg.project = PathBuf::from(v);
                i += 2;
            }
            s if s.starts_with("--project=") => {
                cfg.project = PathBuf::from(&s["--project=".len()..]);
                i += 1;
            }
            "--caller-conv-id" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --caller-conv-id requires an ID");
                    return 2;
                };
                cfg.caller_conv_id = Some(v.clone());
                i += 2;
            }
            s if s.starts_with("--caller-conv-id=") => {
                cfg.caller_conv_id = Some(s["--caller-conv-id=".len()..].to_owned());
                i += 1;
            }
            "--timeout" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --timeout requires seconds");
                    return 2;
                };
                match v.trim().parse::<f64>() {
                    Ok(secs) if secs.is_finite() && secs > 0.0 => cfg.timeout_secs = secs,
                    _ => {
                        eprintln!("error: invalid --timeout `{v}`");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--timeout=") => {
                let v = &s["--timeout=".len()..];
                match v.trim().parse::<f64>() {
                    Ok(secs) if secs.is_finite() && secs > 0.0 => cfg.timeout_secs = secs,
                    _ => {
                        eprintln!("error: invalid --timeout `{v}`");
                        return 2;
                    }
                }
                i += 1;
            }
            other => {
                if action.is_none() && !other.starts_with('-') {
                    action = Some(other.to_owned());
                } else {
                    rest.push(args[i].clone());
                }
                i += 1;
            }
        }
    }

    let Some(act) = action else {
        print_usage();
        return 0;
    };

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return 0;
    }

    match act.as_str() {
        "snapshot" | "list" => cmd_snapshot(&cfg, &rest),
        "tail" => cmd_tail(&cfg, &rest),
        "create" => cmd_create(&cfg, &rest),
        "send" | "follow_up" | "follow-up" => cmd_intervene(&cfg, "follow_up", &rest),
        "steer" => cmd_intervene(&cfg, "steer", &rest),
        "answer" => cmd_intervene(&cfg, "answer", &rest),
        "resume" => cmd_intervene(&cfg, "resume", &rest),
        "stop" | "abort" => cmd_intervene(&cfg, "stop", &rest),
        "watch" => cmd_watch(&cfg, &rest),
        other => {
            eprintln!("error: unknown `tofu conv` action `{other}`");
            print_usage();
            2
        }
    }
}

fn next_flag_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let Some(v) = args.get(*i + 1) else {
        return Err(format!("{flag} requires a value"));
    };
    *i += 2;
    Ok(v.as_str())
}

fn cmd_snapshot(cfg: &ConvCliConfig, args: &[String]) -> i32 {
    let mut params: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project-path" => match next_flag_val(args, &mut i, "--project-path") {
                Ok(v) => params.push(("project_path".into(), v.to_owned())),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--project-path=") => {
                params.push((
                    "project_path".into(),
                    s["--project-path=".len()..].to_owned(),
                ));
                i += 1;
            }
            "--states" => match next_flag_val(args, &mut i, "--states") {
                Ok(v) => params.push(("states".into(), v.to_owned())),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--states=") => {
                params.push(("states".into(), s["--states=".len()..].to_owned()));
                i += 1;
            }
            "--conv-ids" => match next_flag_val(args, &mut i, "--conv-ids") {
                Ok(v) => params.push(("conv_ids".into(), v.to_owned())),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--conv-ids=") => {
                params.push(("conv_ids".into(), s["--conv-ids=".len()..].to_owned()));
                i += 1;
            }
            "--prefix" => match next_flag_val(args, &mut i, "--prefix") {
                Ok(v) => params.push(("prefix".into(), v.to_owned())),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--prefix=") => {
                params.push(("prefix".into(), s["--prefix=".len()..].to_owned()));
                i += 1;
            }
            "--active-only" => {
                params.push(("active_only".into(), "true".into()));
                i += 1;
            }
            "--limit" => match next_flag_val(args, &mut i, "--limit") {
                Ok(v) => params.push(("limit".into(), v.to_owned())),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--limit=") => {
                params.push(("limit".into(), s["--limit=".len()..].to_owned()));
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu conv snapshot`");
                return 2;
            }
        }
    }

    let (host, port, data_dir) = match cfg.resolve_origin() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let headers = cfg.build_headers(&host, &data_dir);
    let mut path = "/api/v4/conversations/snapshot".to_owned();
    if !params.is_empty() {
        path.push('?');
        for (idx, (k, v)) in params.iter().enumerate() {
            if idx > 0 {
                path.push('&');
            }
            path.push_str(&format!("{k}={}", percent_encode(v)));
        }
    }
    let resp = match http_client::request_json_with_headers_unbounded(
        &host,
        port,
        "GET",
        &path,
        None,
        &headers,
        cfg.timeout_secs,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if !(200..300).contains(&resp.status) {
        return emit_api_error(cfg.json, resp.status, &resp.json);
    }
    let data = unwrap_v4_data(&resp.json);
    if cfg.json {
        println!("{}", python_pretty(data));
    } else {
        let sig = data["snapshot_sig"].as_str().unwrap_or("-");
        let total = data["counts"]["total"].as_u64().unwrap_or(0);
        let running = data["counts"]["running"].as_u64().unwrap_or(0);
        let waiting = data["counts"]["waiting_for_user"].as_u64().unwrap_or(0);
        let stalled = data["counts"]["stalled"].as_u64().unwrap_or(0);
        let failed = data["counts"]["failed"].as_u64().unwrap_or(0);
        println!(
            "Conversations: {total} (running={running} waiting_for_user={waiting} stalled={stalled} failed={failed}) sig={sig}"
        );
        if let Some(items) = data["conversations"].as_array() {
            for item in items {
                let cid = item["conv_id"].as_str().unwrap_or("");
                let state = item["run_state"].as_str().unwrap_or("idle");
                let title = item["title"].as_str().unwrap_or("");
                let item_sig = item["state_sig"].as_str().unwrap_or("");
                println!("  [{state:16}] {cid}  {title}  (sig={item_sig})");
                if let Some(qs) = item["pending_questions"].as_array() {
                    for q in qs {
                        let gid = q["guidance_id"].as_str().unwrap_or("");
                        let text = q["question"].as_str().unwrap_or("");
                        println!("      ? [{gid}] {text}");
                    }
                }
            }
        }
    }
    0
}

fn cmd_tail(cfg: &ConvCliConfig, args: &[String]) -> i32 {
    let mut conv_id: Option<String> = None;
    let mut turns: Option<String> = None;
    let mut include_tools = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--turns" | "--tail" | "--limit" => match next_flag_val(args, &mut i, "--turns") {
                Ok(v) => turns = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--turns=") => {
                turns = Some(s["--turns=".len()..].to_owned());
                i += 1;
            }
            "--tools" | "--include-tool-details" => {
                include_tools = true;
                i += 1;
            }
            other if !other.starts_with('-') && conv_id.is_none() => {
                conv_id = Some(other.to_owned());
                i += 1;
            }
            other => {
                eprintln!("error: unknown argument `{other}` for `tofu conv tail`");
                return 2;
            }
        }
    }
    let Some(cid) = conv_id else {
        eprintln!("error: `tofu conv tail` requires <CONV_ID>");
        return 2;
    };
    let (host, port, data_dir) = match cfg.resolve_origin() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let headers = cfg.build_headers(&host, &data_dir);
    let mut path = format!("/api/v4/conversations/{}/tail", percent_encode(&cid));
    let mut qp = Vec::new();
    if let Some(t) = turns {
        qp.push(format!("turns={}", percent_encode(&t)));
    }
    if include_tools {
        qp.push("include_tool_details=true".into());
    }
    if !qp.is_empty() {
        path.push('?');
        path.push_str(&qp.join("&"));
    }
    let resp = match http_client::request_json_with_headers_unbounded(
        &host,
        port,
        "GET",
        &path,
        None,
        &headers,
        cfg.timeout_secs,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if !(200..300).contains(&resp.status) {
        return emit_api_error(cfg.json, resp.status, &resp.json);
    }
    let data = unwrap_v4_data(&resp.json);
    if cfg.json {
        println!("{}", python_pretty(data));
    } else {
        println!(
            "Conversation: {} ({})  state={} sig={}",
            data["conv_id"].as_str().unwrap_or(&cid),
            data["title"].as_str().unwrap_or(""),
            data["run_state"].as_str().unwrap_or("idle"),
            data["state_sig"].as_str().unwrap_or(""),
        );
        if let Some(qs) = data["pending_questions"]
            .as_array()
            .filter(|a| !a.is_empty())
        {
            println!("Pending questions:");
            for q in qs {
                println!(
                    "  [{}] ({}) {}",
                    q["guidance_id"].as_str().unwrap_or(""),
                    q["tool_name"].as_str().unwrap_or(""),
                    q["question"].as_str().unwrap_or(""),
                );
            }
        }
        if let Some(turns) = data["turns"].as_array() {
            for t in turns {
                let role = t["role"].as_str().unwrap_or("?");
                let status = t["status"].as_str().unwrap_or("");
                let content = t["content"].as_str().unwrap_or("");
                println!("--- {role} ({status}) ---\n{content}");
            }
        }
    }
    0
}

fn cmd_create(cfg: &ConvCliConfig, args: &[String]) -> i32 {
    let mut body = Map::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" => match next_flag_val(args, &mut i, "--title") {
                Ok(v) => {
                    body.insert("title".into(), json!(v));
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--title=") => {
                body.insert("title".into(), json!(&s["--title=".len()..]));
                i += 1;
            }
            "--project-path" => match next_flag_val(args, &mut i, "--project-path") {
                Ok(v) => {
                    body.insert("project_path".into(), json!(v));
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--project-path=") => {
                body.insert("project_path".into(), json!(&s["--project-path=".len()..]));
                i += 1;
            }
            "--model" => match next_flag_val(args, &mut i, "--model") {
                Ok(v) => {
                    body.insert("model".into(), json!(v));
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--model=") => {
                body.insert("model".into(), json!(&s["--model=".len()..]));
                i += 1;
            }
            "--message" | "--initial-message" | "-m" => {
                match next_flag_val(args, &mut i, "--message") {
                    Ok(v) => {
                        body.insert("initial_message".into(), json!(v));
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 2;
                    }
                }
            }
            s if s.starts_with("--message=") => {
                body.insert("initial_message".into(), json!(&s["--message=".len()..]));
                i += 1;
            }
            s if s.starts_with("--initial-message=") => {
                body.insert(
                    "initial_message".into(),
                    json!(&s["--initial-message=".len()..]),
                );
                i += 1;
            }
            "--idempotency-key" => match next_flag_val(args, &mut i, "--idempotency-key") {
                Ok(v) => {
                    body.insert("idempotency_key".into(), json!(v));
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--idempotency-key=") => {
                body.insert(
                    "idempotency_key".into(),
                    json!(&s["--idempotency-key=".len()..]),
                );
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu conv create`");
                return 2;
            }
        }
    }

    let (host, port, data_dir) = match cfg.resolve_origin() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let headers = cfg.build_headers(&host, &data_dir);
    let payload = Value::Object(body);
    let resp = match http_client::request_json_with_headers(
        &host,
        port,
        "POST",
        "/api/v4/conversations",
        Some(&payload),
        &headers,
        cfg.timeout_secs,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if !(200..300).contains(&resp.status) {
        return emit_api_error(cfg.json, resp.status, &resp.json);
    }
    let data = unwrap_v4_data(&resp.json);
    if cfg.json {
        println!("{}", python_pretty(data));
    } else {
        println!(
            "Created conversation {} (dispatched={}, state={})",
            data["conv_id"].as_str().unwrap_or(""),
            data["dispatched"].as_bool().unwrap_or(false),
            data["run_state"].as_str().unwrap_or("idle"),
        );
    }
    0
}

fn cmd_intervene(cfg: &ConvCliConfig, action: &str, args: &[String]) -> i32 {
    let mut conv_id: Option<String> = None;
    let mut positional_msg: Vec<String> = Vec::new();
    let mut explicit_msg: Option<String> = None;
    let mut guidance_id: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut model: Option<String> = None;
    let mut idempotency_key: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--message" | "-m" => match next_flag_val(args, &mut i, "--message") {
                Ok(v) => explicit_msg = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--message=") => {
                explicit_msg = Some(s["--message=".len()..].to_owned());
                i += 1;
            }
            "--guidance-id" => match next_flag_val(args, &mut i, "--guidance-id") {
                Ok(v) => guidance_id = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--guidance-id=") => {
                guidance_id = Some(s["--guidance-id=".len()..].to_owned());
                i += 1;
            }
            "--reason" => match next_flag_val(args, &mut i, "--reason") {
                Ok(v) => reason = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--reason=") => {
                reason = Some(s["--reason=".len()..].to_owned());
                i += 1;
            }
            "--model" => match next_flag_val(args, &mut i, "--model") {
                Ok(v) => model = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--model=") => {
                model = Some(s["--model=".len()..].to_owned());
                i += 1;
            }
            "--idempotency-key" => match next_flag_val(args, &mut i, "--idempotency-key") {
                Ok(v) => idempotency_key = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--idempotency-key=") => {
                idempotency_key = Some(s["--idempotency-key=".len()..].to_owned());
                i += 1;
            }
            other if !other.starts_with('-') => {
                if conv_id.is_none() {
                    conv_id = Some(other.to_owned());
                } else {
                    positional_msg.push(other.to_owned());
                }
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu conv {action}`");
                return 2;
            }
        }
    }

    let Some(cid) = conv_id else {
        eprintln!("error: `tofu conv {action}` requires <CONV_ID>");
        return 2;
    };
    let message = explicit_msg.or_else(|| {
        if positional_msg.is_empty() {
            None
        } else {
            Some(positional_msg.join(" "))
        }
    });
    if matches!(action, "follow_up" | "steer" | "answer") && message.is_none() {
        eprintln!("error: `tofu conv {action}` requires a message/response text");
        return 2;
    }

    let mut body = Map::new();
    body.insert("action".into(), json!(action));
    if let Some(m) = message {
        body.insert("message".into(), json!(m));
    }
    if let Some(g) = guidance_id {
        body.insert("guidance_id".into(), json!(g));
    }
    if let Some(r) = reason {
        body.insert("reason".into(), json!(r));
    }
    if let Some(m) = model {
        body.insert("model".into(), json!(m));
    }
    if let Some(k) = idempotency_key {
        body.insert("idempotency_key".into(), json!(k));
    }

    let (host, port, data_dir) = match cfg.resolve_origin() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let headers = cfg.build_headers(&host, &data_dir);
    let path = format!("/api/v4/conversations/{}/intervene", percent_encode(&cid));
    let payload = Value::Object(body);
    let resp = match http_client::request_json_with_headers(
        &host,
        port,
        "POST",
        &path,
        Some(&payload),
        &headers,
        cfg.timeout_secs,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if !(200..300).contains(&resp.status) {
        return emit_api_error(cfg.json, resp.status, &resp.json);
    }
    let data = unwrap_v4_data(&resp.json);
    if cfg.json {
        println!("{}", python_pretty(data));
    } else {
        println!(
            "Intervened ({action}) on {} (delivery={}, audit_id={})",
            data["conv_id"].as_str().unwrap_or(&cid),
            data["delivery"]
                .as_str()
                .or_else(|| data["status"].as_str())
                .unwrap_or("ok"),
            data["audit_id"].as_str().unwrap_or("-"),
        );
    }
    0
}

fn write_flushed_line(
    out: &mut impl std::io::Write,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<()> {
    out.write_fmt(args)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn write_watch_event(
    out: &mut impl std::io::Write,
    json_mode: bool,
    ev: &str,
    data: &str,
) -> std::io::Result<()> {
    if json_mode {
        write_flushed_line(out, format_args!("{data}"))?;
    } else if ev == "ready" {
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            write_flushed_line(
                out,
                format_args!(
                    "[ready] watching conversations (total={}, sig={})",
                    v["counts"]["total"].as_u64().unwrap_or(0),
                    v["snapshot_sig"].as_str().unwrap_or("-"),
                ),
            )?;
        }
    } else if ev == "transition" {
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            let conv = &v["conversation"];
            write_flushed_line(
                out,
                format_args!(
                    "[{}] {} ({}) sig={}",
                    v["event"].as_str().unwrap_or("transition"),
                    conv["conv_id"].as_str().unwrap_or(""),
                    conv["title"].as_str().unwrap_or(""),
                    conv["state_sig"].as_str().unwrap_or(""),
                ),
            )?;
            if let Some(qs) = conv["pending_questions"].as_array() {
                for q in qs {
                    write_flushed_line(
                        out,
                        format_args!(
                            "    ? [{}] {}",
                            q["guidance_id"].as_str().unwrap_or(""),
                            q["question"].as_str().unwrap_or(""),
                        ),
                    )?;
                }
            }
        } else {
            write_flushed_line(out, format_args!("[{ev}] {data}"))?;
        }
    }
    Ok(())
}

fn cmd_watch(cfg: &ConvCliConfig, args: &[String]) -> i32 {
    let mut conv_ids: Option<String> = None;
    let mut events: Option<String> = None;
    let mut once = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--conv-ids" => match next_flag_val(args, &mut i, "--conv-ids") {
                Ok(v) => conv_ids = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--conv-ids=") => {
                conv_ids = Some(s["--conv-ids=".len()..].to_owned());
                i += 1;
            }
            "--events" => match next_flag_val(args, &mut i, "--events") {
                Ok(v) => events = Some(v.to_owned()),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            s if s.starts_with("--events=") => {
                events = Some(s["--events=".len()..].to_owned());
                i += 1;
            }
            "--once" => {
                once = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu conv watch`");
                return 2;
            }
        }
    }

    let (host, port, data_dir) = match cfg.resolve_origin() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let headers = cfg.build_headers(&host, &data_dir);
    let mut path = "/api/v4/conversations/watch-events".to_owned();
    let mut qp = Vec::new();
    if let Some(c) = conv_ids {
        qp.push(format!("conv_ids={}", percent_encode(&c)));
    }
    if let Some(ev) = events {
        qp.push(format!("events={}", percent_encode(&ev)));
    }
    if once {
        qp.push("once=true".into());
    }
    if !qp.is_empty() {
        path.push('?');
        path.push_str(&qp.join("&"));
    }

    let json_mode = cfg.json;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut write_err: Option<std::io::Error> = None;
    if let Err(err) = http_client::stream_sse(
        &host,
        port,
        &path,
        &headers,
        cfg.timeout_secs,
        |ev, data| {
            if let Err(err) = write_watch_event(&mut out, json_mode, ev, data) {
                if err.kind() != std::io::ErrorKind::BrokenPipe {
                    write_err = Some(err);
                }
                return false;
            }
            !(once && ev == "transition")
        },
    ) {
        eprintln!("error: watch stream failed: {err}");
        return 1;
    }
    if let Some(err) = write_err {
        eprintln!("error: watch output failed: {err}");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, BufWriter, Write};

    #[derive(Debug, Default)]
    struct FlushCountingWriter {
        buf: Vec<u8>,
        flushes: usize,
        fail_kind: Option<io::ErrorKind>,
    }

    impl Write for FlushCountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.fail_kind {
                return Err(io::Error::new(kind, "injected write error"));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(kind) = self.fail_kind {
                return Err(io::Error::new(kind, "injected flush error"));
            }
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn write_watch_event_flushes_immediately_through_buffered_writer() {
        let mut buffered = BufWriter::new(FlushCountingWriter::default());

        write_watch_event(
            &mut buffered,
            false,
            "ready",
            r#"{"counts":{"total":2},"snapshot_sig":"sig-1"}"#,
        )
        .unwrap();
        assert_eq!(buffered.get_ref().flushes, 1);
        assert!(buffered.buffer().is_empty());

        write_watch_event(
            &mut buffered,
            false,
            "transition",
            r#"{"event":"needs_input","conversation":{"conv_id":"c1","title":"Build","state_sig":"s2","pending_questions":[{"guidance_id":"g1","question":"Proceed?"}]}}"#,
        )
        .unwrap();
        assert_eq!(buffered.get_ref().flushes, 3);
        assert!(buffered.buffer().is_empty());

        write_watch_event(&mut buffered, true, "ready", r#"{"ok":true}"#).unwrap();
        assert_eq!(buffered.get_ref().flushes, 4);
        assert!(buffered.buffer().is_empty());

        let text = String::from_utf8(buffered.into_inner().unwrap().buf).unwrap();
        let expected = concat!(
            "[ready] watching conversations (total=2, sig=sig-1)\n",
            "[needs_input] c1 (Build) sig=s2\n",
            "    ? [g1] Proceed?\n",
            "{\"ok\":true}\n",
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn write_watch_event_propagates_broken_pipe_without_panicking() {
        let mut writer = FlushCountingWriter {
            fail_kind: Some(io::ErrorKind::BrokenPipe),
            ..Default::default()
        };
        let err = write_watch_event(&mut writer, true, "ready", r#"{"ok":true}"#)
            .expect_err("broken pipe must return Err");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[test]
    fn build_headers_attaches_first_run_token_for_ipv4_mapped_loopback_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-conv-lb-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cfg_dir = dir.join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let tok_path = cfg_dir.join(".first_run_token");
        std::fs::write(&tok_path, "tok_test_123\n").unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let cfg = ConvCliConfig {
            project: dir.clone(),
            api_url: None,
            api_token_env: Some("__TOFU_TEST_UNSET_CONV_TOKEN__".to_owned()),
            caller_conv_id: None,
            timeout_secs: 5.0,
            json: false,
        };
        let has_auth = |host: &str| {
            cfg.build_headers(host, &dir)
                .iter()
                .any(|(k, v)| *k == "Authorization" && v == "Bearer tok_test_123")
        };
        assert!(has_auth("127.0.0.1"));
        assert!(has_auth("[::1]"));
        assert!(has_auth("[::ffff:127.0.0.1]"));
        assert!(!has_auth("[::ffff:1.1.1.1]"));
        assert!(!has_auth("[::ffff:10.0.0.1]"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
