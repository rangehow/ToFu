//! Standalone single-binary headless CLI (`tofu run` & `tofu chat`).
//!
//! Runs completely self-contained with zero daemon and zero database by driving
//! [`super::agent_runner::AgentRunner`] in-process over `MemoryStore` +
//! `ProductionToolPort` + `ScratchArtifactOffloader`, with optional `--server URL`
//! forwarding to a live ToFu server's `/api/v4/agent/run`.

use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::agent_runner::{
    infer_protocol, parse_reasoning_effort, AgentRunner, StandaloneRunConfig,
    VALID_REASONING_EFFORTS,
};
use super::cancel::CancelToken;
use super::jsonl_session::{
    export_atif_trajectory_with_options, utc_rfc3339_now, write_atif_atomic, AtifExportOptions,
    JsonlTreeSession,
};
use super::ports::{ApprovalDecision, ApprovalGatePort, EventSink};
use super::session::SessionOutcome;
use super::settlement::TerminalKind;
use super::tools::surface::ToolProfile;
use super::types::{Message, Role, ToolCall};

/// Process-wide exclusion flag ensuring concurrent in-process unit tests do not
/// race on POSIX `sigaction` installation while real `tofu run` processes always
/// install the audited `SIGTERM`/`SIGINT` self-pipe handler.
static HEADLESS_SIGNAL_ACTIVE: AtomicBool = AtomicBool::new(false);

struct HeadlessSignalGuard {
    #[cfg(any(unix, windows))]
    _inner: Option<super::serve::signals::SignalGuard>,
    owns_slot: bool,
    received_sig: Arc<AtomicI32>,
}

impl HeadlessSignalGuard {
    fn install(cancel: &CancelToken) -> Self {
        let received_sig = Arc::new(AtomicI32::new(0));
        #[cfg(any(unix, windows))]
        {
            if HEADLESS_SIGNAL_ACTIVE
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Self {
                    _inner: None,
                    owns_slot: false,
                    received_sig,
                };
            }
            let cancel_cb = cancel.clone();
            let sig_slot = Arc::clone(&received_sig);
            let installed = super::serve::signals::SignalGuard::install(move || {
                let sig = super::serve::signals::stop_signal().unwrap_or(libc::SIGTERM);
                let _ = sig_slot.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
                let reason = if sig == libc::SIGINT {
                    "sigint"
                } else {
                    "sigterm"
                };
                cancel_cb.cancel(reason);
            });
            match installed {
                Ok(guard) => Self {
                    _inner: Some(guard),
                    owns_slot: true,
                    received_sig,
                },
                Err(_) => {
                    HEADLESS_SIGNAL_ACTIVE.store(false, Ordering::Release);
                    Self {
                        _inner: None,
                        owns_slot: false,
                        received_sig,
                    }
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = cancel;
            Self {
                owns_slot: false,
                received_sig,
            }
        }
    }

    fn received_signal(&self) -> Option<i32> {
        let sig = self.received_sig.load(Ordering::SeqCst);
        (sig > 0).then_some(sig)
    }

    fn signal_reason(&self) -> Option<&'static str> {
        let sig = self.received_signal()?;
        #[cfg(any(unix, windows))]
        {
            Some(if sig == libc::SIGINT {
                "sigint"
            } else {
                "sigterm"
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = sig;
            Some("sigterm")
        }
    }
}

impl Drop for HeadlessSignalGuard {
    fn drop(&mut self) {
        #[cfg(any(unix, windows))]
        {
            // Drop inner SignalGuard first so previous OS signal handlers are
            // restored and the watcher thread joins before releasing the slot.
            self._inner.take();
        }
        if self.owns_slot {
            HEADLESS_SIGNAL_ACTIVE.store(false, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Text,
    Json,
}

/// Real-time structured NDJSON event sink for `tofu run --mode json`.
struct NdjsonEventSink {
    out: Mutex<io::Stdout>,
}

impl NdjsonEventSink {
    fn new() -> Self {
        Self {
            out: Mutex::new(io::stdout()),
        }
    }

    fn emit_line(&self, payload: &Value) {
        if let Ok(mut w) = self.out.lock() {
            let _ = serde_json::to_writer(&mut *w, payload);
            let _ = w.write_all(b"\n");
            let _ = w.flush();
        }
    }
}

impl EventSink for NdjsonEventSink {
    fn publish(&self, event: &Value) {
        let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("event");
        let mapped = match ev_type {
            "delta" | "content_delta" => {
                let text = event
                    .get("content")
                    .or_else(|| event.get("delta"))
                    .or_else(|| event.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if text.is_empty() {
                    return;
                }
                json!({
                    "type": "delta",
                    "timestamp": utc_rfc3339_now(),
                    "text": text,
                })
            }
            "thinking" | "thinking_delta" => {
                let text = event
                    .get("thinking")
                    .or_else(|| event.get("content"))
                    .or_else(|| event.get("delta"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if text.is_empty() {
                    return;
                }
                json!({
                    "type": "thinking_delta",
                    "timestamp": utc_rfc3339_now(),
                    "text": text,
                })
            }
            "tool_start" => json!({
                "type": "tool_start",
                "timestamp": utc_rfc3339_now(),
                "tool": event
                    .get("toolName")
                    .or_else(|| event.get("tool"))
                    .or_else(|| event.get("name"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "call_id": event
                    .get("toolCallId")
                    .or_else(|| event.get("call_id"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "query": event.get("query").cloned().unwrap_or(Value::Null),
            }),
            "tool_end" | "tool_result" => json!({
                "type": "tool_end",
                "timestamp": utc_rfc3339_now(),
                "tool": event
                    .get("toolName")
                    .or_else(|| event.get("tool"))
                    .or_else(|| event.get("name"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "call_id": event
                    .get("toolCallId")
                    .or_else(|| event.get("call_id"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "is_error": event
                    .get("isError")
                    .or_else(|| event.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
            "round_usage" => json!({
                "type": "usage",
                "timestamp": utc_rfc3339_now(),
                "usage": event.get("usage").cloned().unwrap_or_else(|| event.clone()),
            }),
            _ => return,
        };
        self.emit_line(&mapped);
    }
}

/// Real-time terminal streaming sink for `tofu run --mode text` and `tofu chat`.
struct TerminalTextSink {
    streamed_any_text: AtomicBool,
    show_tools_stderr: bool,
}

impl TerminalTextSink {
    fn new(show_tools_stderr: bool) -> Self {
        Self {
            streamed_any_text: AtomicBool::new(false),
            show_tools_stderr,
        }
    }

    fn streamed_text(&self) -> bool {
        self.streamed_any_text.load(Ordering::Relaxed)
    }
}

impl EventSink for TerminalTextSink {
    fn publish(&self, event: &Value) {
        let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "delta" | "content_delta" => {
                if let Some(text) = event
                    .get("content")
                    .or_else(|| event.get("delta"))
                    .or_else(|| event.get("text"))
                    .and_then(Value::as_str)
                {
                    if !text.is_empty() {
                        self.streamed_any_text.store(true, Ordering::Relaxed);
                        let mut out = io::stdout();
                        let _ = out.write_all(text.as_bytes());
                        let _ = out.flush();
                    }
                }
            }
            "tool_start" if self.show_tools_stderr => {
                let tool = event
                    .get("toolName")
                    .or_else(|| event.get("tool"))
                    .or_else(|| event.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let query = event.get("query").and_then(Value::as_str).unwrap_or("");
                let mut err = io::stderr();
                if query.is_empty() {
                    let _ = writeln!(err, "\n[{tool}]");
                } else {
                    let clipped: String = query.chars().take(120).collect();
                    let _ = writeln!(err, "\n[{tool}: {clipped}]");
                }
                let _ = err.flush();
            }
            _ => {}
        }
    }
}

/// Interactive terminal approval gate for `tofu chat --approve`.
struct TerminalApprovalGate {
    always_allow: AtomicBool,
    require_tools: HashSet<String>,
}

impl TerminalApprovalGate {
    fn new() -> Self {
        let require_tools: HashSet<String> = [
            "write_file",
            "edit_file",
            "multi_edit",
            "delete_file",
            "move_file",
            "apply_patch",
            "run_command",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        Self {
            always_allow: AtomicBool::new(false),
            require_tools,
        }
    }
}

impl ApprovalGatePort for TerminalApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        !self.always_allow.load(Ordering::Relaxed) && self.require_tools.contains(&call.name)
    }

    fn await_approval(
        &self,
        _guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        if cancel.is_cancelled() {
            return ApprovalDecision::Cancelled;
        }
        if self.always_allow.load(Ordering::Relaxed) {
            return ApprovalDecision::Approved;
        }
        let preview: String = call.arguments.chars().take(180).collect();
        let mut err = io::stderr();
        let _ = write!(
            err,
            "\nApprove `{}` ({preview})? [y/N/a(lways)]: ",
            call.name
        );
        let _ = err.flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_err() {
            return ApprovalDecision::Denied("interactive approval stdin closed".into());
        }
        if cancel.is_cancelled() {
            return ApprovalDecision::Cancelled;
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => ApprovalDecision::Approved,
            "a" | "always" => {
                self.always_allow.store(true, Ordering::Relaxed);
                ApprovalDecision::Approved
            }
            _ => ApprovalDecision::Denied(format!("User denied `{}`", call.name)),
        }
    }
}

fn resolve_api_key(api_key_env: Option<&str>, protocol: crate::wire::Protocol) -> String {
    if let Some(var) = api_key_env {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    let fallbacks: &[&str] = match protocol {
        crate::wire::Protocol::Anthropic => {
            &["ANTHROPIC_API_KEY", "TOFU_API_KEY", "OPENAI_API_KEY"]
        }
        crate::wire::Protocol::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY", "TOFU_API_KEY"],
        _ => &["OPENAI_API_KEY", "TOFU_API_KEY", "ANTHROPIC_API_KEY"],
    };
    for var in fallbacks {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    String::new()
}

fn resolve_default_provider_url() -> String {
    for var in ["TOFU_PROVIDER_URL", "OPENAI_BASE_URL", "OPENAI_API_BASE"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    "https://api.openai.com/v1".to_owned()
}

fn resolve_default_model() -> String {
    for var in ["TOFU_MODEL", "OPENAI_MODEL"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    "gpt-4o".to_owned()
}

fn print_run_usage() {
    println!(
        "\
Usage: tofu run [OPTIONS] [PROMPT]

Run ToFu's headless coding agent directly (zero daemon, zero DB required; or pass --server URL).

Options:
  -p, --prompt <TEXT>         Prompt text (also reads piped stdin if omitted)
      --cwd <DIR>             Workspace directory (default: current directory)
      --model <MODEL>         Model identifier (default: $TOFU_MODEL / $OPENAI_MODEL / gpt-4o)
      --provider-url <URL>    Provider base URL (default: $TOFU_PROVIDER_URL / $OPENAI_BASE_URL)
      --api-key-env <VAR>     Env var holding provider API key (default: OPENAI_API_KEY)
      --protocol <PROTO>      Wire protocol: openai | responses | anthropic | gemini (auto)
      --profile <PROFILE>     Tool profile: minimal | coding | full (default: minimal)
      --reasoning-effort <L>  Reasoning effort: off | none | minimal | low | medium | high | xhigh | max
      --mode <MODE>           Output mode: text | json (default: text; json streams NDJSON)
      --session <FILE.jsonl>  Append-only JSONL tree session file (resume + append)
      --export-atif <FILE>    Export ATIF-v1.7 trajectory JSON atomically (flushes on SIGTERM/SIGINT)
      --system <TEXT>         Additional custom system prompt text
      --max-tokens <N>        Max output tokens per round (default: 16384)
      --temperature <F>       Sampling temperature
      --context-window <N>    Explicit context window override
      --server <URL>          Execute remotely via a ToFu server POST /api/v4/agent/run
  -h, --help                  Show this help"
    );
}

fn print_chat_usage() {
    println!(
        "\
Usage: tofu chat [OPTIONS]

Minimal streaming terminal coding REPL powered by AgentRunner (zero daemon, zero DB).

Options:
      --model <MODEL>         Model identifier (default: $TOFU_MODEL / $OPENAI_MODEL / gpt-4o)
      --cwd <DIR>             Workspace directory (default: current directory)
      --resume <ID|FILE>      Resume or create a named JSONL tree session
      --profile <PROFILE>     Tool profile: minimal | coding | full (default: coding)
      --reasoning-effort <L>  Reasoning effort: off | none | minimal | low | medium | high | xhigh | max
      --provider-url <URL>    Provider base URL (default: $TOFU_PROVIDER_URL / $OPENAI_BASE_URL)
      --api-key-env <VAR>     Env var holding provider API key (default: OPENAI_API_KEY)
      --protocol <PROTO>      Wire protocol: openai | responses | anthropic | gemini (auto)
      --approve               Prompt interactively [y/N/a] before file writes and run_command
      --server <URL>          Execute turns against a remote ToFu server
  -h, --help                  Show this help

Interactive commands:
  /model [MODEL]              Show or switch active model
  /profile [minimal|coding|full] Show or switch tool profile
  /reasoning [LEVEL|clear]    Show, switch, or clear reasoning effort
  /session                    Show session ID, JSONL path, model, and message count
  /clear                      Start a clean branch in the session tree
  /tree [NODE_ID]             Display session tree (or switch active branch to NODE_ID)
  /compact                    Compact older history into a concise summary node
  /help                       Show commands
  /exit                       Quit REPL"
    );
}

#[allow(clippy::too_many_arguments)]
fn run_remote_server_agent(
    server_url: &str,
    prompt: &str,
    cwd: &Path,
    model: &str,
    profile: ToolProfile,
    reasoning_effort: Option<&str>,
    mode: OutputMode,
    export_atif: Option<&PathBuf>,
) -> i32 {
    let url = format!("{}/api/v4/agent/run", server_url.trim_end_matches('/'));
    let api_key = std::env::var("TOFU_API_KEY").unwrap_or_default();
    let mut payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "workspace": cwd.to_string_lossy(),
        "profile": profile.as_str(),
        "trajectory": if export_atif.is_some() { "atif" } else { "summary" },
        "stream": false,
    });
    if let Some(eff) = reasoning_effort {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("reasoning_effort".into(), json!(eff));
        }
    }
    let mut req = ureq::post(&url).set("Content-Type", "application/json");
    if !api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {api_key}"));
    }
    let body_str = payload.to_string();
    let resp_str = match req.send_string(&body_str) {
        Ok(resp) => match resp.into_string() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tofu run --server: failed reading response: {e}");
                return 1;
            }
        },
        Err(ureq::Error::Status(code, resp)) => {
            let err_body = resp.into_string().unwrap_or_default();
            eprintln!("tofu run --server: HTTP {code}: {err_body}");
            return 1;
        }
        Err(e) => {
            eprintln!("tofu run --server: request to {url} failed: {e}");
            return 1;
        }
    };
    let body: Value = match serde_json::from_str(&resp_str) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("tofu run --server: invalid JSON response: {e}");
            return 1;
        }
    };
    let data = body.get("data").unwrap_or(&body);
    if let Some(atif_path) = export_atif {
        if let Some(traj) = data.get("trajectory") {
            let _ = write_atif_atomic(atif_path, traj);
        }
    }
    match mode {
        OutputMode::Json => {
            println!("{}", serde_json::to_string(data).unwrap_or_default());
        }
        OutputMode::Text => {
            let text = data
                .get("output")
                .or_else(|| data.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            println!("{text}");
        }
    }
    0
}

/// Entry point for `tofu run` / `tofu-engine run` returning an `ExitCode`.
pub fn run_headless_cli(args: &[String]) -> ExitCode {
    ExitCode::from(run_headless_cli_code(args).clamp(0, 255) as u8)
}

/// Entry point for `tofu run` returning a numeric exit code (`0`, `1`, `2`).
pub fn run_headless_cli_code(args: &[String]) -> i32 {
    let mut prompt: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut model: Option<String> = None;
    let mut provider_url: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut protocol_arg: Option<String> = None;
    let mut profile = ToolProfile::MinimalCoding;
    let mut reasoning_effort: Option<&'static str> = None;
    let mut mode = OutputMode::Text;
    let mut session_path: Option<PathBuf> = None;
    let mut export_atif_path: Option<PathBuf> = None;
    let mut system_prompt: Option<String> = None;
    let mut max_tokens: u64 = 16_384;
    let mut temperature: Option<f64> = None;
    let mut context_window: Option<u64> = None;
    let mut server_url: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_run_usage();
                return 0;
            }
            "-p" | "--prompt" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --prompt requires a value");
                    return 2;
                }
                prompt = Some(args[i].clone());
            }
            "--cwd" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --cwd requires a path");
                    return 2;
                }
                cwd = Some(PathBuf::from(&args[i]));
            }
            "--model" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --model requires a value");
                    return 2;
                }
                model = Some(args[i].clone());
            }
            "--provider-url" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --provider-url requires a URL");
                    return 2;
                }
                provider_url = Some(args[i].clone());
            }
            "--api-key-env" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --api-key-env requires an env var name");
                    return 2;
                }
                api_key_env = Some(args[i].clone());
            }
            "--protocol" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --protocol requires a value");
                    return 2;
                }
                protocol_arg = Some(args[i].clone());
            }
            "--profile" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --profile requires minimal|coding|full");
                    return 2;
                }
                match ToolProfile::parse(&args[i]) {
                    Some(p) => profile = p,
                    None => {
                        eprintln!(
                            "tofu run: invalid --profile {:?} (expected minimal|coding|full)",
                            args[i]
                        );
                        return 2;
                    }
                }
            }
            "--reasoning-effort" => {
                i += 1;
                if i >= args.len() {
                    eprintln!(
                        "tofu run: --reasoning-effort requires one of {}",
                        VALID_REASONING_EFFORTS.join("|")
                    );
                    return 2;
                }
                match parse_reasoning_effort(&args[i]) {
                    Some(eff) => reasoning_effort = Some(eff),
                    None => {
                        eprintln!(
                            "tofu run: invalid --reasoning-effort {:?} (expected {})",
                            args[i],
                            VALID_REASONING_EFFORTS.join("|")
                        );
                        return 2;
                    }
                }
            }
            "--mode" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --mode requires text|json");
                    return 2;
                }
                match args[i].to_ascii_lowercase().as_str() {
                    "text" => mode = OutputMode::Text,
                    "json" | "ndjson" => mode = OutputMode::Json,
                    other => {
                        eprintln!("tofu run: invalid --mode {other:?} (expected text|json)");
                        return 2;
                    }
                }
            }
            "--session" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --session requires a file path");
                    return 2;
                }
                session_path = Some(PathBuf::from(&args[i]));
            }
            "--export-atif" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --export-atif requires a file path");
                    return 2;
                }
                export_atif_path = Some(PathBuf::from(&args[i]));
            }
            "--system" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --system requires text");
                    return 2;
                }
                system_prompt = Some(args[i].clone());
            }
            "--max-tokens" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --max-tokens requires an integer");
                    return 2;
                }
                match args[i].parse::<u64>() {
                    Ok(v) if v > 0 => max_tokens = v,
                    _ => {
                        eprintln!("tofu run: invalid --max-tokens {:?}", args[i]);
                        return 2;
                    }
                }
            }
            "--temperature" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --temperature requires a number");
                    return 2;
                }
                match args[i].parse::<f64>() {
                    Ok(v) => temperature = Some(v),
                    Err(_) => {
                        eprintln!("tofu run: invalid --temperature {:?}", args[i]);
                        return 2;
                    }
                }
            }
            "--context-window" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --context-window requires an integer");
                    return 2;
                }
                match args[i].parse::<u64>() {
                    Ok(v) if v > 0 => context_window = Some(v),
                    _ => {
                        eprintln!("tofu run: invalid --context-window {:?}", args[i]);
                        return 2;
                    }
                }
            }
            "--server" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --server requires a URL");
                    return 2;
                }
                server_url = Some(args[i].clone());
            }
            other if other.starts_with('-') => {
                eprintln!("tofu run: unknown option {other:?}");
                return 2;
            }
            positional => {
                if let Some(existing) = &mut prompt {
                    existing.push(' ');
                    existing.push_str(positional);
                } else {
                    prompt = Some(positional.to_owned());
                }
            }
        }
        i += 1;
    }

    // Read piped stdin when prompt was omitted.
    if prompt.is_none() && !io::stdin().is_terminal() {
        let mut buf = String::new();
        if io::stdin().read_to_string(&mut buf).is_ok() && !buf.trim().is_empty() {
            prompt = Some(buf);
        }
    }
    let Some(prompt_text) = prompt.filter(|s| !s.trim().is_empty()) else {
        eprintln!("tofu run: missing prompt (pass -p PROMPT, positional argument, or pipe stdin)");
        return 2;
    };

    let workspace =
        cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let model = model.unwrap_or_else(resolve_default_model);

    if let Some(ref srv) = server_url {
        return run_remote_server_agent(
            srv,
            &prompt_text,
            &workspace,
            &model,
            profile,
            reasoning_effort,
            mode,
            export_atif_path.as_ref(),
        );
    }

    let provider_url = provider_url.unwrap_or_else(resolve_default_provider_url);
    let protocol = infer_protocol(&provider_url, &model, protocol_arg.as_deref());
    let api_key = resolve_api_key(api_key_env.as_deref(), protocol);

    let mut session = match session_path {
        Some(ref path) => {
            match JsonlTreeSession::open_or_create(path, &workspace, &model, profile.as_str()) {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("tofu run: failed to open session {}: {e}", path.display());
                    return 1;
                }
            }
        }
        None => None,
    };

    let mut history: Vec<Message> = session
        .as_ref()
        .map(JsonlTreeSession::active_branch_messages)
        .unwrap_or_default();
    let user_msg = Message::text(Role::User, prompt_text);
    if let Some(sess) = session.as_mut() {
        let _ = sess.append_message(&user_msg);
    }
    history.push(user_msg);
    let prior_len = history.len();

    let mut run_cfg =
        StandaloneRunConfig::new(workspace.clone(), model.clone(), provider_url, api_key);
    run_cfg.protocol = protocol;
    run_cfg.profile = profile;
    run_cfg.reasoning_effort = reasoning_effort.map(str::to_owned);
    run_cfg.system_prompt = system_prompt;
    run_cfg.max_tokens = max_tokens;
    run_cfg.temperature = temperature;
    run_cfg.context_window = context_window;
    if let Some(sess) = session.as_ref() {
        run_cfg.conversation_id = sess.session_id().to_owned();
    }

    let runner = AgentRunner::new(run_cfg);
    let cancel = CancelToken::new();
    let signal_guard = HeadlessSignalGuard::install(&cancel);

    let ndjson_sink = (mode == OutputMode::Json).then(NdjsonEventSink::new);
    let text_sink = (mode == OutputMode::Text).then(|| TerminalTextSink::new(false));
    if let Some(sink) = &ndjson_sink {
        let (wire_tools, _, sys) = runner.build_surface_and_system_prompt();
        let tool_bytes = serde_json::to_string(&wire_tools)
            .map(|s| s.len())
            .unwrap_or(0);
        let mut start_ev = json!({
            "type": "session_start",
            "timestamp": utc_rfc3339_now(),
            "session_id": runner.config().conversation_id,
            "model": model,
            "profile": profile.as_str(),
            "cwd": workspace.to_string_lossy(),
            "wire_tools": wire_tools.len(),
            "tool_schema_bytes": tool_bytes,
            "system_prompt_bytes": sys.as_ref().map_or(0, String::len),
        });
        if let Some(eff) = reasoning_effort {
            if let Some(obj) = start_ev.as_object_mut() {
                obj.insert("reasoning_effort".into(), json!(eff));
            }
        }
        sink.emit_line(&start_ev);
        sink.emit_line(&json!({
            "type": "turn_start",
            "timestamp": utc_rfc3339_now(),
        }));
    }

    let sink_ref: Option<&dyn EventSink> = match (&ndjson_sink, &text_sink) {
        (Some(s), _) => Some(s as &dyn EventSink),
        (_, Some(s)) => Some(s as &dyn EventSink),
        _ => None,
    };

    let result = match runner.run_turn(&history, sink_ref, None, &cancel) {
        Ok(res) => res,
        Err(err) => {
            if let Some(atif_path) = export_atif_path {
                let sig_reason = signal_guard.signal_reason();
                let fallback_outcome = SessionOutcome {
                    kind: if sig_reason.is_some() {
                        TerminalKind::Aborted
                    } else {
                        TerminalKind::Error
                    },
                    terminal_committed: false,
                    settlement_error: None,
                    pending_terminal: None,
                    pending_steer_acks: Vec::new(),
                    pending_steer_requeues: Vec::new(),
                    control_errors: Vec::new(),
                    finish_reason: Some(sig_reason.unwrap_or("error").to_owned()),
                    content: String::new(),
                    end_turn_reason: None,
                    silent: false,
                    error_kind: Some(sig_reason.unwrap_or("runner_error").to_owned()),
                    error_detail: Some(err.clone()),
                    request_count: 0,
                    requests: Vec::new(),
                    tools: Vec::new(),
                    fallbacks: Vec::new(),
                    billing_labels: Vec::new(),
                    usage_rounds: Vec::new(),
                    usage_totals: Default::default(),
                    events: Vec::new(),
                    messages: history.clone(),
                };
                let atif = export_atif_trajectory_with_options(
                    &runner.config().conversation_id,
                    &model,
                    profile.as_str(),
                    Some(&workspace),
                    &fallback_outcome,
                    &AtifExportOptions {
                        reasoning_effort,
                        exit_reason: Some(sig_reason.unwrap_or("error")),
                        interrupted: sig_reason.is_some(),
                        trajectory_id: Some(&runner.config().task_id),
                        notes: Some(&err),
                    },
                );
                let _ = write_atif_atomic(&atif_path, &atif);
            }
            if let Some(sink) = &ndjson_sink {
                sink.emit_line(&json!({
                    "type": "error",
                    "timestamp": utc_rfc3339_now(),
                    "detail": err,
                }));
            } else {
                eprintln!("tofu run: {err}");
            }
            let exit_code = signal_guard.received_signal().map_or(1, |sig| 128 + sig);
            drop(signal_guard);
            return exit_code;
        }
    };

    // Append newly produced non-system messages into the JSONL tree session.
    if let Some(sess) = session.as_mut() {
        let non_system: Vec<&Message> = result
            .outcome
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .collect();
        for msg in non_system.into_iter().skip(prior_len) {
            let _ = sess.append_message(msg);
        }
    }

    if let Some(atif_path) = export_atif_path {
        if let Err(e) = write_atif_atomic(&atif_path, &result.atif_trajectory) {
            eprintln!(
                "tofu run: failed to write ATIF trajectory {}: {e}",
                atif_path.display()
            );
            drop(signal_guard);
            return 1;
        }
    }

    let sig_received = signal_guard.received_signal();
    let failed = result.outcome.kind != TerminalKind::Done
        || result.outcome.error_kind.is_some()
        || result.outcome.finish_reason.as_deref() == Some("error")
        || sig_received.is_some();
    match mode {
        OutputMode::Json => {
            if let Some(sink) = &ndjson_sink {
                sink.emit_line(&json!({
                    "type": "turn_end",
                    "timestamp": utc_rfc3339_now(),
                    "finish_reason": result.outcome.finish_reason,
                    "exit_reason": result.atif_trajectory.pointer("/extra/exit_reason"),
                    "rounds": result.outcome.request_count,
                    "usage": {
                        "prompt_tokens": result.outcome.usage_totals.input_tokens,
                        "completion_tokens": result.outcome.usage_totals.output_tokens,
                        "cache_read_tokens": result.outcome.usage_totals.cache_read_tokens,
                        "reasoning_tokens": result.outcome.usage_totals.thinking_tokens,
                        "cost_usd": result.outcome.usage_totals.estimated_cost_usd,
                    },
                }));
                if failed {
                    sink.emit_line(&json!({
                        "type": "error",
                        "timestamp": utc_rfc3339_now(),
                        "error_kind": result
                            .outcome
                            .error_kind
                            .as_deref()
                            .or_else(|| signal_guard.signal_reason()),
                        "detail": result.outcome.error_detail,
                        "output": result.output,
                    }));
                } else {
                    sink.emit_line(&json!({
                        "type": "done",
                        "timestamp": utc_rfc3339_now(),
                        "output": result.output,
                        "model": result.model,
                        "wire_tools": result.wire_tools.len(),
                        "system_prompt_bytes": result.system_prompt_bytes,
                        "tool_schema_bytes": result.tool_schema_bytes,
                    }));
                }
            }
        }
        OutputMode::Text => {
            if let Some(sink) = &text_sink {
                if !sink.streamed_text() && !result.output.is_empty() {
                    print!("{}", result.output);
                }
                if !result.output.ends_with('\n')
                    && (sink.streamed_text() || !result.output.is_empty())
                {
                    println!();
                }
            }
            if failed {
                if let Some(detail) = result.outcome.error_detail.as_deref() {
                    eprintln!("tofu run error: {detail}");
                }
            }
        }
    }

    let exit_code = if let Some(sig) = sig_received {
        128 + sig
    } else if failed {
        1
    } else {
        0
    };
    drop(signal_guard);
    exit_code
}

/// Entry point for `tofu chat` / `tofu-engine chat` returning an `ExitCode`.
pub fn run_chat_cli(args: &[String]) -> ExitCode {
    ExitCode::from(run_chat_cli_code(args).clamp(0, 255) as u8)
}

/// Entry point for `tofu chat` streaming terminal coding REPL returning a numeric exit code.
pub fn run_chat_cli_code(args: &[String]) -> i32 {
    let mut cwd: Option<PathBuf> = None;
    let mut model: Option<String> = None;
    let mut resume_id: Option<String> = None;
    let mut profile = ToolProfile::CodingWithSearch;
    let mut reasoning_effort: Option<&'static str> = None;
    let mut provider_url: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut protocol_arg: Option<String> = None;
    let mut require_approval = false;
    let mut server_url: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_chat_usage();
                return 0;
            }
            "--cwd" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --cwd requires a path");
                    return 2;
                }
                cwd = Some(PathBuf::from(&args[i]));
            }
            "--model" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --model requires a value");
                    return 2;
                }
                model = Some(args[i].clone());
            }
            "--resume" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --resume requires a session ID or .jsonl path");
                    return 2;
                }
                resume_id = Some(args[i].clone());
            }
            "--profile" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --profile requires minimal|coding|full");
                    return 2;
                }
                match ToolProfile::parse(&args[i]) {
                    Some(p) => profile = p,
                    None => {
                        eprintln!("tofu chat: invalid --profile {:?}", args[i]);
                        return 2;
                    }
                }
            }
            "--reasoning-effort" => {
                i += 1;
                if i >= args.len() {
                    eprintln!(
                        "tofu chat: --reasoning-effort requires one of {}",
                        VALID_REASONING_EFFORTS.join("|")
                    );
                    return 2;
                }
                match parse_reasoning_effort(&args[i]) {
                    Some(eff) => reasoning_effort = Some(eff),
                    None => {
                        eprintln!(
                            "tofu chat: invalid --reasoning-effort {:?} (expected {})",
                            args[i],
                            VALID_REASONING_EFFORTS.join("|")
                        );
                        return 2;
                    }
                }
            }
            "--provider-url" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --provider-url requires a URL");
                    return 2;
                }
                provider_url = Some(args[i].clone());
            }
            "--api-key-env" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --api-key-env requires a variable name");
                    return 2;
                }
                api_key_env = Some(args[i].clone());
            }
            "--protocol" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --protocol requires a value");
                    return 2;
                }
                protocol_arg = Some(args[i].clone());
            }
            "--approve" => {
                require_approval = true;
            }
            "--server" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --server requires a URL");
                    return 2;
                }
                server_url = Some(args[i].clone());
            }
            other => {
                eprintln!("tofu chat: unknown option {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    let workspace =
        cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let model = model.unwrap_or_else(resolve_default_model);
    let provider_url = provider_url.unwrap_or_else(resolve_default_provider_url);
    let protocol = infer_protocol(&provider_url, &model, protocol_arg.as_deref());
    let api_key = resolve_api_key(api_key_env.as_deref(), protocol);

    let session_file = match resume_id {
        Some(ref id) => JsonlTreeSession::resolve_session_path(id),
        None => {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            JsonlTreeSession::default_sessions_dir().join(format!("chat-{ts}.jsonl"))
        }
    };
    let mut session =
        match JsonlTreeSession::open_or_create(&session_file, &workspace, &model, profile.as_str())
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tofu chat: failed to initialize session: {e}");
                return 1;
            }
        };

    let mut run_cfg =
        StandaloneRunConfig::new(workspace.clone(), model.clone(), provider_url, api_key);
    run_cfg.protocol = protocol;
    run_cfg.profile = profile;
    run_cfg.reasoning_effort = reasoning_effort.map(str::to_owned);
    run_cfg.conversation_id = session.session_id().to_owned();
    let mut runner = AgentRunner::new(run_cfg);
    let approval_gate = require_approval.then(TerminalApprovalGate::new);

    let mut history = session.active_branch_messages();
    eprintln!(
        "ToFu chat | model={} | profile={} | reasoning={} | cwd={} | session={} ({} msgs)",
        runner.config().model,
        runner.config().profile.as_str(),
        runner
            .config()
            .reasoning_effort
            .as_deref()
            .unwrap_or("default"),
        workspace.display(),
        session.session_id(),
        history.len(),
    );
    eprintln!("Type a message or /help (/model, /profile, /reasoning, /session, /clear, /tree, /compact, /exit).");

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let mut turn_counter: u64 = 1;

    loop {
        line.clear();
        {
            let mut err = io::stderr();
            let _ = write!(err, "\n> ");
            let _ = err.flush();
        }
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("tofu chat: stdin error: {e}");
                break;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('/') {
            let mut parts = trimmed.split_whitespace();
            let cmd = parts.next().unwrap_or("");
            let arg = parts.next();
            match cmd {
                "/exit" | "/quit" => break,
                "/help" => {
                    eprintln!("Commands: /model [M], /profile [minimal|coding|full], /reasoning [LEVEL|clear], /session, /clear, /tree [NODE], /compact, /exit");
                    continue;
                }
                "/model" => {
                    if let Some(new_model) = arg {
                        runner.config_mut().model = new_model.to_owned();
                        let _ = session.append_model_change(new_model);
                        eprintln!("Switched model to {new_model}");
                    } else {
                        eprintln!("Current model: {}", runner.config().model);
                    }
                    continue;
                }
                "/profile" => {
                    if let Some(raw) = arg {
                        if let Some(new_profile) = ToolProfile::parse(raw) {
                            runner.config_mut().profile = new_profile;
                            let _ = session.append_profile_change(new_profile.as_str());
                            eprintln!("Switched tool profile to {}", new_profile.as_str());
                        } else {
                            eprintln!("Invalid profile {raw:?} (expected minimal|coding|full)");
                        }
                    } else {
                        eprintln!("Current profile: {}", runner.config().profile.as_str());
                    }
                    continue;
                }
                "/reasoning" => {
                    if let Some(raw) = arg {
                        if raw.eq_ignore_ascii_case("clear") || raw.eq_ignore_ascii_case("default")
                        {
                            runner.config_mut().reasoning_effort = None;
                            eprintln!("Cleared explicit reasoning effort (provider default).");
                        } else if let Some(eff) = parse_reasoning_effort(raw) {
                            runner.config_mut().reasoning_effort = Some(eff.to_owned());
                            eprintln!("Switched reasoning effort to {eff}");
                        } else {
                            eprintln!(
                                "Invalid reasoning effort {raw:?} (expected {}|clear)",
                                VALID_REASONING_EFFORTS.join("|")
                            );
                        }
                    } else {
                        eprintln!(
                            "Current reasoning effort: {}",
                            runner
                                .config()
                                .reasoning_effort
                                .as_deref()
                                .unwrap_or("default")
                        );
                    }
                    continue;
                }
                "/session" => {
                    eprintln!(
                        "session_id={} path={} model={} profile={} reasoning={} leaf={} active_messages={} entries={}",
                        session.session_id(),
                        session.path().display(),
                        runner.config().model,
                        runner.config().profile.as_str(),
                        runner
                            .config()
                            .reasoning_effort
                            .as_deref()
                            .unwrap_or("default"),
                        session.leaf_id().unwrap_or("none"),
                        history.len(),
                        session.entry_count(),
                    );
                    continue;
                }
                "/clear" => {
                    let _ = session.reset_branch("user_clear");
                    history.clear();
                    eprintln!("Started clean branch in session {}", session.session_id());
                    continue;
                }
                "/tree" => {
                    if let Some(node_id) = arg {
                        if session.checkout_node(node_id) {
                            history = session.active_branch_messages();
                            eprintln!(
                                "Checked out node {node_id} ({} active messages)",
                                history.len()
                            );
                        } else {
                            eprintln!("Unknown node {node_id:?}");
                        }
                    } else {
                        print!("{}", session.render_tree());
                    }
                    continue;
                }
                "/compact" => {
                    if history.len() <= 2 {
                        eprintln!("History is already compact ({} messages).", history.len());
                        continue;
                    }
                    let dropped = history.len();
                    let mut summary_lines = Vec::new();
                    for msg in &history {
                        if matches!(msg.role, Role::User | Role::Assistant) && !msg.is_meta {
                            let role = if msg.role == Role::User {
                                "User"
                            } else {
                                "Assistant"
                            };
                            let snippet: String =
                                msg.content.replace('\n', " ").chars().take(200).collect();
                            if !snippet.is_empty() {
                                summary_lines.push(format!("- {role}: {snippet}"));
                            }
                        }
                    }
                    let summary = if summary_lines.is_empty() {
                        "Earlier session turns compacted.".to_owned()
                    } else {
                        summary_lines.join("\n")
                    };
                    let _ = session.append_compaction(&summary, dropped);
                    history = session.active_branch_messages();
                    eprintln!("Compacted {dropped} messages into 1 summary node.");
                    continue;
                }
                other => {
                    eprintln!("Unknown command {other:?} (try /help)");
                    continue;
                }
            }
        }

        if let Some(ref srv) = server_url {
            let _ = run_remote_server_agent(
                srv,
                trimmed,
                &workspace,
                &runner.config().model,
                runner.config().profile,
                runner.config().reasoning_effort.as_deref(),
                OutputMode::Text,
                None,
            );
            continue;
        }

        let user_msg = Message::text(Role::User, trimmed.to_owned());
        let _ = session.append_message(&user_msg);
        history.push(user_msg);
        let prior_len = history.len();

        runner.config_mut().task_id = format!("{}-t{turn_counter}", session.session_id());
        turn_counter += 1;

        let cancel = CancelToken::new();
        let sink = TerminalTextSink::new(true);
        let gate_ref = approval_gate.as_ref().map(|g| g as &dyn ApprovalGatePort);
        match runner.run_turn(&history, Some(&sink), gate_ref, &cancel) {
            Ok(result) => {
                if !sink.streamed_text() && !result.output.is_empty() {
                    print!("{}", result.output);
                }
                println!();
                let non_system: Vec<Message> = result
                    .outcome
                    .messages
                    .into_iter()
                    .filter(|m| m.role != Role::System)
                    .collect();
                for msg in non_system.iter().skip(prior_len) {
                    let _ = session.append_message(msg);
                }
                history = non_system;
            }
            Err(err) => {
                eprintln!("\nError: {err}");
            }
        }
    }

    0
}
