//! Claude Code CLI adapter (`claude -p --output-format stream-json`).
//!
//! The installed `claude` binary owns its login, native history, and native
//! tool execution. ToFu never reads, copies, or refreshes `~/.claude`
//! credentials and strips ambient API-key environment variables unless the
//! runtime binding explicitly supplies them under `options.env`.

use crate::contracts::{
    ContextAuthority, EventKind, RuntimeBinding, RuntimeCapabilities, RuntimeError, RuntimeEvent,
    RuntimeModel, RuntimeProbe, RuntimeSession, RuntimeTurnResult, RuntimeUsage, TurnRequest,
    TurnStatus,
};
use crate::process::{
    ensure_executable_dir_in_path, read_bounded_line, resolve_cli_executable_with_extra_dirs,
    ChildGroupGuard, DEFAULT_MAX_LINE_BYTES, TOOLCHAIN_ENV_VARS,
};
#[cfg(unix)]
use crate::process::{safe_process_group_id, TERMINATE_GRACE, TERMINATE_POLL};
use crate::scope::{stop_unit, unit_was_oom_killed, wrap_scoped_command, ScopeEnvironment};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const DRIVER: &str = "claude_code";
const PROTOCOL: &str = "claude-stream-json-v1";
const CLAUDE_EXTRA_HOME_BINS: &[&str] = &[".claude/local"];

const CHILD_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "CLAUDE_CONFIG_DIR",
];

const SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

pub fn capabilities(mcp: bool) -> RuntimeCapabilities {
    RuntimeCapabilities {
        context_authority: ContextAuthority::External,
        supports_model_round: false,
        supports_system_prompt: true,
        supports_context_injection: true,
        supports_native_resume: true,
        supports_native_fork: true,
        supports_native_compaction: false,
        supports_steering: true,
        supports_mcp: mcp,
        supports_approvals: false,
        supports_usage: true,
        supports_background_execution: false,
        protocol_version: PROTOCOL.to_string(),
        evidence: vec![
            "claude -p --output-format stream-json --verbose".to_string(),
            "claude -p --input-format stream-json --output-format stream-json".to_string(),
            "claude --resume / --fork-session".to_string(),
        ],
    }
}

/// Concurrent steering handle for an active steerable [`ClaudeRuntime`] turn.
#[derive(Clone)]
pub struct ClaudeSteerHandle {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    steering_enabled: Arc<AtomicBool>,
}

impl ClaudeSteerHandle {
    /// Deliver a mid-turn user steering frame over Claude's `--input-format stream-json` stdin pipe.
    pub fn steer(&self, text: &str) -> Result<(), RuntimeError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(RuntimeError::invalid("steer text must be non-empty"));
        }
        if !self.steering_enabled.load(Ordering::SeqCst) {
            return Err(RuntimeError::unsupported("supports_steering"));
        }
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stdin) = guard.as_mut() else {
            return Err(RuntimeError::unavailable("claude_turn_not_active"));
        };
        write_stream_json_user_frame(stdin, trimmed)
    }

    /// Close stdin cleanly to signal EOF to the running Claude child.
    pub fn finish_input(&self) {
        let _ = self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn write_stream_json_user_frame(stdin: &mut ChildStdin, text: &str) -> Result<(), RuntimeError> {
    let frame = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": text,
        },
    });
    let mut encoded = serde_json::to_vec(&frame)
        .map_err(|_| RuntimeError::protocol("could not encode Claude stream-json frame"))?;
    encoded.push(b'\n');
    stdin
        .write_all(&encoded)
        .and_then(|_| stdin.flush())
        .map_err(|_| RuntimeError::unavailable("claude_stdin_closed"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveChildPid {
    generation: u64,
    pid: u32,
    escalation_started: bool,
}

#[derive(Clone)]
pub struct ClaudeCancelHandle {
    cancelled: Arc<AtomicBool>,
    child_pid: Arc<Mutex<Option<ActiveChildPid>>>,
}

#[cfg(unix)]
fn signal_and_schedule_escalation(child_pid: &Arc<Mutex<Option<ActiveChildPid>>>) {
    let escalate_gen = {
        let mut guard = child_pid.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.as_mut() else {
            return;
        };
        let Some(pgid) = safe_process_group_id(entry.pid) else {
            return;
        };
        // SAFETY: holding `child_pid` prevents `ActiveClaudeChild` from reaping
        // the leader and releasing its PGID (> 1) while we signal the group.
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        if entry.escalation_started {
            None
        } else {
            entry.escalation_started = true;
            Some(entry.generation)
        }
    };
    let Some(target_gen) = escalate_gen else {
        return;
    };
    let child_pid_bg = Arc::clone(child_pid);
    let spawned = std::thread::Builder::new()
        .name("tofu-claude-cancel-escalate".to_string())
        .spawn(move || {
            let steps = (TERMINATE_GRACE.as_millis() / TERMINATE_POLL.as_millis()).max(1);
            for _ in 0..steps {
                {
                    let guard = child_pid_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.is_none_or(|entry| entry.generation != target_gen) {
                        return;
                    }
                }
                std::thread::sleep(TERMINATE_POLL);
            }
            let guard = child_pid_bg.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = (*guard).filter(|entry| entry.generation == target_gen) {
                if let Some(pgid) = safe_process_group_id(entry.pid) {
                    // SAFETY: holding `child_pid` guarantees this exact generation's
                    // leader is still unreaped, so its PGID (> 1) cannot be recycled.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
            }
        });
    if spawned.is_err() {
        let guard = child_pid.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = (*guard).filter(|entry| entry.generation == target_gen) {
            if let Some(pgid) = safe_process_group_id(entry.pid) {
                // SAFETY: fallback immediate escalation under lock while leader is unreaped.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
}

impl ClaudeCancelHandle {
    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        signal_and_schedule_escalation(&self.child_pid);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

pub struct ClaudeRuntime {
    binding: RuntimeBinding,
    sequence: u64,
    next_pid_generation: u64,
    cancelled: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<ActiveChildPid>>>,
    active_stdin: Arc<Mutex<Option<ChildStdin>>>,
    steering_active: Arc<AtomicBool>,
}

impl ClaudeRuntime {
    pub fn new(binding: RuntimeBinding) -> Result<Self, RuntimeError> {
        if binding.driver != DRIVER {
            return Err(RuntimeError::invalid("expected claude_code driver"));
        }
        binding.validate()?;
        Ok(Self {
            binding,
            sequence: 0,
            next_pid_generation: 0,
            cancelled: Arc::new(AtomicBool::new(false)),
            active_pid: Arc::new(Mutex::new(None)),
            active_stdin: Arc::new(Mutex::new(None)),
            steering_active: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn binding(&self) -> &RuntimeBinding {
        &self.binding
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        capabilities(self.binding.option_value("mcp_servers").is_some())
    }

    pub fn cancel_handle(&self) -> ClaudeCancelHandle {
        ClaudeCancelHandle {
            cancelled: Arc::clone(&self.cancelled),
            child_pid: Arc::clone(&self.active_pid),
        }
    }

    pub fn steer_handle(&self) -> ClaudeSteerHandle {
        ClaudeSteerHandle {
            stdin: Arc::clone(&self.active_stdin),
            steering_enabled: Arc::clone(&self.steering_active),
        }
    }

    pub fn steer(&self, text: &str) -> Result<(), RuntimeError> {
        self.steer_handle().steer(text)
    }

    fn steering_enabled(&self, request: &TurnRequest) -> bool {
        self.binding
            .option_value("steering")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || request
                .metadata
                .get("steering")
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }

    /// Passive probe: resolves the executable and runs `claude --version`
    /// without opening a session, loading MCP servers, or triggering login.
    pub fn probe(&self) -> RuntimeProbe {
        self.probe_with_timeout(crate::acp::ACP_CONNECT_LIVENESS_DEADLINE)
    }

    fn probe_with_timeout(&self, timeout: std::time::Duration) -> RuntimeProbe {
        let mut env = self.child_environment();
        let Some(executable) = resolve_cli_executable_with_extra_dirs(
            &self.binding.executable,
            "claude",
            &env,
            CLAUDE_EXTRA_HOME_BINS,
        ) else {
            return RuntimeProbe {
                state: "missing_cli".to_string(),
                driver: DRIVER.to_string(),
                capabilities: None,
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: "claude_command_missing".to_string(),
            };
        };
        ensure_executable_dir_in_path(&executable, &mut env);
        let mut command = Command::new(&executable);
        command.arg("--version").env_clear().envs(&env);
        let output = match run_bounded_version_probe(&mut command, timeout) {
            Ok(output) => output,
            Err(err) => {
                let issue = match err {
                    VersionProbeError::SpawnFailed => "claude_version_failed",
                    VersionProbeError::TimedOut => "claude_version_timeout",
                };
                return RuntimeProbe {
                    state: "unavailable".to_string(),
                    driver: DRIVER.to_string(),
                    capabilities: Some(self.capabilities()),
                    models: Vec::new(),
                    account: BTreeMap::new(),
                    issue: issue.to_string(),
                };
            }
        };
        if !output.status.success() {
            return RuntimeProbe {
                state: "unavailable".to_string(),
                driver: DRIVER.to_string(),
                capabilities: Some(self.capabilities()),
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: "claude_version_nonzero".to_string(),
            };
        }
        let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let mut account = BTreeMap::new();
        if !version.is_empty() {
            account.insert("cli_version".to_string(), json!(version));
        }
        RuntimeProbe {
            state: "ready".to_string(),
            driver: DRIVER.to_string(),
            capabilities: Some(self.capabilities()),
            models: default_claude_models(),
            account,
            issue: String::new(),
        }
    }

    fn child_environment(&self) -> BTreeMap<String, String> {
        let mut environment = BTreeMap::new();
        for (name, value) in std::env::vars() {
            if SECRET_ENV.contains(&name.as_str()) {
                continue;
            }
            if CHILD_ENV
                .iter()
                .chain(TOOLCHAIN_ENV_VARS.iter())
                .any(|allowed| allowed.eq_ignore_ascii_case(&name))
            {
                environment.insert(name, value);
            }
        }
        if let Some(home) = self.binding.option_string("home") {
            environment.insert("HOME".to_string(), home);
        }
        if let Some(config_dir) = self.binding.option_string("claude_config_dir") {
            environment.insert("CLAUDE_CONFIG_DIR".to_string(), config_dir);
        }
        if let Some(Value::Object(extra)) = self.binding.options.get("env") {
            for (name, value) in extra {
                if let Some(value) = value.as_str() {
                    environment.insert(name.clone(), value.to_string());
                }
            }
        }
        environment
    }

    fn next_seq(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// Execute one Claude Code agent turn, streaming portable `RuntimeEvent`s.
    ///
    /// - `resume_session`: when present, passes `--resume <external_session_id>`
    ///   (and `--fork-session` when `fork` is true).
    /// - `system_prompt`: passed via `--append-system-prompt` when non-empty.
    pub fn run_turn(
        &mut self,
        conversation_id: &str,
        resume_session: Option<&RuntimeSession>,
        fork: bool,
        system_prompt: &str,
        request: &TurnRequest,
        on_event: &mut dyn FnMut(RuntimeEvent),
    ) -> Result<RuntimeTurnResult, RuntimeError> {
        request.validate()?;
        self.cancelled.store(false, Ordering::SeqCst);

        let mut env = self.child_environment();
        let executable = resolve_cli_executable_with_extra_dirs(
            &self.binding.executable,
            "claude",
            &env,
            CLAUDE_EXTRA_HOME_BINS,
        )
        .ok_or_else(|| RuntimeError::unavailable("claude_command_missing"))?;
        ensure_executable_dir_in_path(&executable, &mut env);
        let cwd = resolve_cwd(&self.binding, request)?;

        let steerable = self.steering_enabled(request);
        let mut args = vec![
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--include-partial-messages".to_string(),
        ];
        if steerable {
            args.push("--input-format".to_string());
            args.push("stream-json".to_string());
        }
        if !request.model.trim().is_empty() {
            args.push("--model".to_string());
            args.push(request.model.trim().to_string());
        }
        if !system_prompt.trim().is_empty() {
            args.push("--append-system-prompt".to_string());
            args.push(system_prompt.trim().to_string());
        }
        if let Some(session) = resume_session {
            session.validate()?;
            args.push("--resume".to_string());
            args.push(session.external_session_id.clone());
            if fork {
                args.push("--fork-session".to_string());
            }
        }
        if let Some(mcp_servers) = self.binding.option_value("mcp_servers") {
            let config = serde_json::to_string(&json!({ "mcpServers": mcp_servers }))
                .map_err(|_| RuntimeError::invalid("invalid mcp_servers configuration"))?;
            args.push("--mcp-config".to_string());
            args.push(config);
        }
        if !steerable {
            // Prompt passed as final positional argument after `--` so prompts
            // starting with `-` can never be parsed as flags.
            args.push("--".to_string());
            args.push(request.text.clone());
        }

        let scope_env = if self
            .binding
            .option_value("use_systemd_scope")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            ScopeEnvironment::detect(&env)
        } else {
            ScopeEnvironment {
                systemd_run: None,
                systemctl: None,
                runtime_dir: None,
            }
        };
        let scoped = wrap_scoped_command(
            executable.to_str().unwrap_or_default(),
            &args,
            DRIVER,
            false,
            &scope_env,
        );

        let mut command = Command::new(&scoped.program);
        command
            .args(&scoped.args)
            .current_dir(&cwd)
            .stdin(if steerable {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .envs(&env);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let child = command
            .spawn()
            .map_err(|_| RuntimeError::unavailable("claude_spawn_failed"))?;
        self.next_pid_generation = self.next_pid_generation.saturating_add(1);
        let mut active_child = ActiveClaudeChild::new(
            child,
            self.next_pid_generation,
            scoped.unit.as_deref(),
            &scope_env,
            Arc::clone(&self.active_pid),
            Arc::clone(&self.active_stdin),
            Arc::clone(&self.steering_active),
            &self.cancelled,
        );

        if steerable {
            let mut stdin = active_child
                .child_mut()
                .and_then(|c| c.stdin.take())
                .ok_or_else(|| RuntimeError::unavailable("claude_stdin_missing"))?;
            write_stream_json_user_frame(&mut stdin, &request.text)?;
            *self.active_stdin.lock().unwrap_or_else(|e| e.into_inner()) = Some(stdin);
            self.steering_active.store(true, Ordering::SeqCst);
        } else {
            self.steering_active.store(false, Ordering::SeqCst);
        }

        let stdout = active_child
            .child_mut()
            .and_then(|c| c.stdout.take())
            .ok_or_else(|| RuntimeError::unavailable("claude_stdout_missing"))?;

        let mut external_session_id = resume_session
            .map(|s| s.external_session_id.clone())
            .unwrap_or_default();
        let turn_id = format!("claude-turn-{}", self.next_seq());
        let start_seq = self.next_seq();
        on_event(RuntimeEvent::new(
            EventKind::TurnStarted,
            &turn_id,
            start_seq,
        ));

        let mut accumulated_text = String::new();
        let mut final_text: Option<String> = None;
        let mut usage: Option<RuntimeUsage> = None;
        let mut status = TurnStatus::Completed;
        let mut terminal_error: Option<RuntimeError> = None;
        let mut saw_result = false;

        let mut reader = BufReader::new(stdout);
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                status = TurnStatus::Cancelled;
                break;
            }
            let line = match read_bounded_line(
                &mut reader,
                DEFAULT_MAX_LINE_BYTES,
                "claude_read_failed",
            ) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    terminal_error = Some(error);
                    break;
                }
            };
            if line.is_empty() {
                continue;
            }
            let value: Value = match serde_json::from_slice(&line) {
                Ok(value) => value,
                Err(_) => {
                    terminal_error = Some(RuntimeError::protocol("invalid Claude stream frame"));
                    break;
                }
            };
            if let Some(sid) = value.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    external_session_id = sid.to_string();
                }
            }

            match value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "stream_event" => {
                    if let Some(delta_text) = extract_stream_text_delta(&value) {
                        accumulated_text.push_str(delta_text);
                        let seq = self.next_seq();
                        on_event(
                            RuntimeEvent::new(EventKind::AgentMessageDelta, &turn_id, seq)
                                .with_payload(json!({ "delta": delta_text })),
                        );
                    } else if let Some(thinking) = extract_stream_thinking_delta(&value) {
                        let seq = self.next_seq();
                        on_event(
                            RuntimeEvent::new(EventKind::Reasoning, &turn_id, seq)
                                .with_payload(json!({ "delta": thinking })),
                        );
                    }
                }
                "assistant" => {
                    if let Some(content) =
                        value.pointer("/message/content").and_then(Value::as_array)
                    {
                        for block in content {
                            match block
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                            {
                                "text" => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        if accumulated_text.is_empty() && !text.is_empty() {
                                            accumulated_text.push_str(text);
                                        }
                                        let seq = self.next_seq();
                                        on_event(
                                            RuntimeEvent::new(
                                                EventKind::AgentMessage,
                                                &turn_id,
                                                seq,
                                            )
                                            .with_payload(json!({ "text": text })),
                                        );
                                    }
                                }
                                "thinking" => {
                                    if let Some(text) =
                                        block.get("thinking").and_then(Value::as_str)
                                    {
                                        let seq = self.next_seq();
                                        on_event(
                                            RuntimeEvent::new(EventKind::Reasoning, &turn_id, seq)
                                                .with_payload(json!({ "text": text })),
                                        );
                                    }
                                }
                                "tool_use" => {
                                    let name =
                                        block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let id =
                                        block.get("id").and_then(Value::as_str).unwrap_or_default();
                                    let seq = self.next_seq();
                                    on_event(
                                        RuntimeEvent::new(EventKind::ToolCall, &turn_id, seq)
                                            .with_payload(json!({
                                                "tool_call_id": id,
                                                "name": name,
                                                "status": "started",
                                            })),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "result" => {
                    saw_result = true;
                    if let Some(parsed_usage) = parse_claude_usage(&value) {
                        let seq = self.next_seq();
                        on_event(
                            RuntimeEvent::new(EventKind::Usage, &turn_id, seq).with_payload(
                                serde_json::to_value(&parsed_usage).unwrap_or(Value::Null),
                            ),
                        );
                        usage = Some(parsed_usage);
                    }
                    if let Some(result_text) = value.get("result").and_then(Value::as_str) {
                        final_text = Some(result_text.to_string());
                    }
                    let is_error = value
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_error {
                        status = TurnStatus::Failed;
                        if let Some(classified) = classify_claude_result_error(&value) {
                            terminal_error = Some(classified);
                        }
                    }
                    if steerable {
                        // Drop stdin so the stream-json child observes EOF and exits cleanly.
                        let _ = self
                            .active_stdin
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take();
                        break;
                    }
                }
                _ => {}
            }
        }

        let oom_killed = active_child.finish_and_check_oom();

        if self.cancelled.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        if oom_killed {
            return Err(RuntimeError::unavailable("oom_killed"));
        }
        if let Some(error) = terminal_error {
            return Err(error);
        }
        if !saw_result {
            return Err(RuntimeError::unavailable("claude_stream_closed"));
        }

        let end_seq = self.next_seq();
        on_event(
            RuntimeEvent::new(EventKind::TurnCompleted, &turn_id, end_seq)
                .with_payload(json!({ "status": status })),
        );

        let generation = match resume_session {
            Some(prev) if fork => prev.generation + 1,
            Some(prev) => prev.generation,
            None => 1,
        };
        if external_session_id.is_empty() {
            external_session_id = turn_id.clone();
        }
        let session = RuntimeSession {
            runtime_instance_id: self.binding.runtime_instance_id.clone(),
            external_session_id,
            conversation_id: conversation_id.to_string(),
            environment_id: self.binding.environment_id.clone(),
            workspace_id: cwd.to_string_lossy().into_owned(),
            generation,
            metadata: BTreeMap::new(),
        };

        let text = final_text
            .filter(|t| !t.is_empty())
            .unwrap_or(accumulated_text);

        Ok(RuntimeTurnResult {
            session,
            turn_id,
            status,
            text,
            usage,
            error: String::new(),
            metadata: BTreeMap::new(),
        })
    }
}

fn extract_stream_text_delta(value: &Value) -> Option<&str> {
    let delta = value.pointer("/event/delta")?;
    if delta.get("type").and_then(Value::as_str) == Some("text_delta") {
        delta.get("text").and_then(Value::as_str)
    } else {
        None
    }
}

fn extract_stream_thinking_delta(value: &Value) -> Option<&str> {
    let delta = value.pointer("/event/delta")?;
    if delta.get("type").and_then(Value::as_str) == Some("thinking_delta") {
        delta.get("thinking").and_then(Value::as_str)
    } else {
        None
    }
}

fn parse_claude_usage(value: &Value) -> Option<RuntimeUsage> {
    let usage = value.get("usage")?;
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
    let cached_input_tokens = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let total_tokens = match (input_tokens, output_tokens) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        _ => None,
    };
    let cost_usd = value.get("total_cost_usd").and_then(Value::as_f64);
    let parsed = RuntimeUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_output_tokens: None,
        cost_usd,
        source: DRIVER.to_string(),
    };
    parsed.is_known().then_some(parsed)
}

fn classify_claude_result_error(value: &Value) -> Option<RuntimeError> {
    let subtype = value
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let result_text = value
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if result_text.contains("rate limit")
        || result_text.contains("usage limit")
        || subtype.contains("rate_limit")
    {
        return Some(RuntimeError::unavailable("usage_limit_exceeded"));
    }
    if result_text.contains("not logged in")
        || result_text.contains("login required")
        || result_text.contains("authentication")
    {
        return Some(RuntimeError::auth_required("claude_login_required"));
    }
    None
}

fn default_claude_models() -> Vec<RuntimeModel> {
    vec![
        RuntimeModel {
            id: "claude-sonnet-4-6".to_string(),
            name: "Claude Sonnet 4.6".to_string(),
            is_default: true,
            hidden: false,
        },
        RuntimeModel {
            id: "claude-opus-4-6".to_string(),
            name: "Claude Opus 4.6".to_string(),
            is_default: false,
            hidden: false,
        },
    ]
}

fn resolve_cwd(binding: &RuntimeBinding, request: &TurnRequest) -> Result<PathBuf, RuntimeError> {
    let candidate = if !request.workspace.trim().is_empty() {
        PathBuf::from(request.workspace.trim())
    } else if !binding.cwd.trim().is_empty() {
        PathBuf::from(binding.cwd.trim())
    } else {
        std::env::current_dir().map_err(|_| RuntimeError::invalid("runtime cwd is unavailable"))?
    };
    if !candidate.is_absolute() || !candidate.is_dir() {
        return Err(RuntimeError::invalid(
            "runtime cwd must be an existing absolute path",
        ));
    }
    Ok(candidate)
}

enum VersionProbeError {
    SpawnFailed,
    TimedOut,
}

fn read_stdout_bounded_and_drain<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

fn run_bounded_version_probe(
    command: &mut Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output, VersionProbeError> {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    // Mirrors `crate::process::TERMINATE_POLL` (module-private in `process.rs`).
    const EXIT_POLL: Duration = Duration::from_millis(10);

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command
        .spawn()
        .map_err(|_| VersionProbeError::SpawnFailed)?;
    let mut guard = ChildGroupGuard::new(child);
    let stdout = guard
        .child_mut()
        .and_then(|c| c.stdout.take())
        .ok_or(VersionProbeError::SpawnFailed)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let _ = tx.send(read_stdout_bounded_and_drain(
            stdout,
            DEFAULT_MAX_LINE_BYTES,
        ));
    });
    let deadline = Instant::now().checked_add(timeout);
    let recv_result = match deadline {
        Some(dl) => rx.recv_timeout(dl.saturating_duration_since(Instant::now())),
        None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    };
    let stdout_bytes = match recv_result {
        Ok(bytes) => {
            let _ = reader.join();
            bytes
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Terminate the process group and detach the reader so a descendant
            // that escaped the group cannot block cleanup on an open pipe.
            drop(guard);
            drop(reader);
            return Err(VersionProbeError::TimedOut);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            drop(guard);
            let _ = reader.join();
            return Err(VersionProbeError::SpawnFailed);
        }
    };
    let status = loop {
        let Some(child) = guard.child_mut() else {
            return Err(VersionProbeError::SpawnFailed);
        };
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Some(dl) = deadline {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        drop(guard);
                        return Err(VersionProbeError::TimedOut);
                    }
                    std::thread::sleep(remaining.min(EXIT_POLL));
                } else {
                    std::thread::sleep(EXIT_POLL);
                }
            }
            Err(_) => {
                drop(guard);
                return Err(VersionProbeError::SpawnFailed);
            }
        }
    };
    let _ = guard.into_inner();
    Ok(std::process::Output {
        status,
        stdout: stdout_bytes,
        stderr: Vec::new(),
    })
}

/// RAII owner for an active Claude CLI subprocess. Clears active steering/PID
/// handles, terminates and reaps the child's process group, and stops any
/// transient systemd scope on every exit path (including setup errors).
struct ActiveClaudeChild<'a> {
    child: Option<ChildGroupGuard>,
    unit: Option<&'a str>,
    scope_env: &'a ScopeEnvironment,
    active_pid: Arc<Mutex<Option<ActiveChildPid>>>,
    active_stdin: Arc<Mutex<Option<ChildStdin>>>,
    steering_active: Arc<AtomicBool>,
}

impl<'a> ActiveClaudeChild<'a> {
    fn new(
        child: Child,
        generation: u64,
        unit: Option<&'a str>,
        scope_env: &'a ScopeEnvironment,
        active_pid: Arc<Mutex<Option<ActiveChildPid>>>,
        active_stdin: Arc<Mutex<Option<ChildStdin>>>,
        steering_active: Arc<AtomicBool>,
        cancelled: &AtomicBool,
    ) -> Self {
        let guard = ChildGroupGuard::new(child);
        *active_pid.lock().unwrap_or_else(|e| e.into_inner()) =
            guard.id().map(|pid| ActiveChildPid {
                generation,
                pid,
                escalation_started: false,
            });
        if cancelled.load(Ordering::SeqCst) {
            #[cfg(unix)]
            signal_and_schedule_escalation(&active_pid);
        }
        Self {
            child: Some(guard),
            unit,
            scope_env,
            active_pid,
            active_stdin,
            steering_active,
        }
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut().and_then(ChildGroupGuard::child_mut)
    }

    fn clear_handles_and_reap(&mut self) {
        self.steering_active.store(false, Ordering::SeqCst);
        let _ = self
            .active_stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // Clear `active_pid` before reaping so a concurrent cancel handle or
        // escalation thread cannot signal a recycled PID after `wait()` completes.
        *self.active_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(self.child.take());
    }

    /// Reap the child, query transient systemd scope OOM status BEFORE stopping
    /// the unit (since `stop_unit` tears down/collects the unit), then stop the unit.
    fn finish_and_check_oom(mut self) -> bool {
        self.clear_handles_and_reap();
        let oom_killed = self
            .unit
            .is_some_and(|unit| unit_was_oom_killed(unit, self.scope_env));
        if let Some(unit) = self.unit.take() {
            stop_unit(unit, self.scope_env);
        }
        oom_killed
    }
}

impl Drop for ActiveClaudeChild<'_> {
    fn drop(&mut self) {
        self.clear_handles_and_reap();
        if let Some(unit) = self.unit.take() {
            stop_unit(unit, self.scope_env);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Materialize an executable shell script through a short-lived `/bin/sh`
    /// child so this multi-threaded test process never opens the executable
    /// inode for writing (preventing concurrent `fork()`/`execve()` `ETXTBSY`).
    fn write_fixture_script(dir: &Path, body: &str) -> PathBuf {
        let script = dir.join("fake-claude.sh");
        let content = format!("#!/bin/sh\n{body}\n");
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                script.to_str().expect("utf8 script path"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh to write fixture script");
        {
            let mut stdin = child.stdin.take().expect("script writer stdin");
            stdin
                .write_all(content.as_bytes())
                .expect("write fixture script bytes");
        }
        let output = child.wait_with_output().expect("wait for script writer");
        assert!(
            output.status.success(),
            "failed to materialize fixture script {}: {}",
            script.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        script
    }

    #[test]
    fn streams_deltas_tool_calls_usage_and_resume_flags() {
        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.txt");
        let script = write_fixture_script(
            dir.path(),
            &format!(
                r#"if [ "$1" = "--version" ]; then echo "2.1.0 (Claude Code)"; exit 0; fi
printf '%s\n' "$@" > "{}"
echo '{{"type":"system","subtype":"init","session_id":"cl-sess-42"}}'
echo '{{"type":"stream_event","session_id":"cl-sess-42","event":{{"type":"content_block_delta","delta":{{"type":"thinking_delta","thinking":"plan"}}}}}}'
echo '{{"type":"stream_event","session_id":"cl-sess-42","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Hello "}}}}}}'
echo '{{"type":"stream_event","session_id":"cl-sess-42","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"ToFu"}}}}}}'
echo '{{"type":"assistant","session_id":"cl-sess-42","message":{{"content":[{{"type":"tool_use","id":"tu_1","name":"Bash"}}]}} }}'
echo '{{"type":"result","subtype":"success","is_error":false,"session_id":"cl-sess-42","result":"Hello ToFu","total_cost_usd":0.0042,"usage":{{"input_tokens":120,"output_tokens":30,"cache_read_input_tokens":80}}}}'
"#,
                args_log.display()
            ),
        );

        let binding = RuntimeBinding {
            runtime_instance_id: "claude-main".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: script.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::new(),
        };
        let mut runtime = ClaudeRuntime::new(binding).unwrap();

        let probe = runtime.probe();
        assert_eq!(probe.state, "ready");
        assert_eq!(
            probe.account.get("cli_version").and_then(Value::as_str),
            Some("2.1.0 (Claude Code)")
        );

        let req = TurnRequest {
            text: "Say hi".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let mut events = Vec::new();
        let result = runtime
            .run_turn("conv-1", None, false, "Be concise.", &req, &mut |ev| {
                events.push(ev)
            })
            .unwrap();

        assert_eq!(result.status, TurnStatus::Completed);
        assert_eq!(result.text, "Hello ToFu");
        assert_eq!(result.session.external_session_id, "cl-sess-42");
        assert_eq!(
            result.usage.as_ref().and_then(|u| u.input_tokens),
            Some(120)
        );
        assert_eq!(
            result.usage.as_ref().and_then(|u| u.cached_input_tokens),
            Some(80)
        );
        assert!(events
            .iter()
            .any(|e| e.kind == EventKind::AgentMessageDelta));
        assert!(events.iter().any(|e| e.kind == EventKind::Reasoning));
        assert!(events.iter().any(|e| e.kind == EventKind::ToolCall));
        assert!(events.iter().any(|e| e.kind == EventKind::Usage));

        // Second turn resumes & forks the native session cleanly.
        let forked = runtime
            .run_turn("conv-2", Some(&result.session), true, "", &req, &mut |_| {})
            .unwrap();
        assert_eq!(forked.session.generation, 2);
        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        assert!(recorded_args.contains("--resume"));
        assert!(recorded_args.contains("cl-sess-42"));
        assert!(recorded_args.contains("--fork-session"));
    }

    #[test]
    fn classifies_usage_limit_and_auth_errors_without_leaking_raw_prose() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_fixture_script(
            dir.path(),
            r#"echo '{"type":"result","subtype":"error","is_error":true,"session_id":"cl-1","result":"Usage limit reached for account secret@example.com"}'"#,
        );
        let binding = RuntimeBinding {
            runtime_instance_id: "claude-main".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: script.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::new(),
        };
        let mut runtime = ClaudeRuntime::new(binding).unwrap();
        let req = TurnRequest {
            text: "hi".to_string(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let err = runtime
            .run_turn("conv-1", None, false, "", &req, &mut |_| {})
            .unwrap_err();
        assert_eq!(err, RuntimeError::unavailable("usage_limit_exceeded"));
        assert!(!err.to_string().contains("secret@example.com"));
    }

    #[test]
    fn delivers_mid_turn_steer_frame_over_stream_json_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.txt");
        let stdin_log = dir.path().join("stdin.jsonl");
        let script = write_fixture_script(
            dir.path(),
            &format!(
                r#"printf '%s\n' "$@" > "{}"
IFS= read -r first_line || exit 1
printf '%s\n' "$first_line" >> "{}"
echo '{{"type":"system","subtype":"init","session_id":"cl-steer-1"}}'
echo '{{"type":"stream_event","session_id":"cl-steer-1","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Step 1. "}}}}}}'
IFS= read -r steer_line || exit 2
printf '%s\n' "$steer_line" >> "{}"
echo '{{"type":"stream_event","session_id":"cl-steer-1","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Steered!"}}}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"session_id":"cl-steer-1","result":"Step 1. Steered!","usage":{{"input_tokens":40,"output_tokens":12}}}}'
"#,
                args_log.display(),
                stdin_log.display(),
                stdin_log.display(),
            ),
        );

        let mut options = BTreeMap::new();
        options.insert("steering".to_string(), json!(true));
        let binding = RuntimeBinding {
            runtime_instance_id: "claude-steer".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: script.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options,
        };
        let mut runtime = ClaudeRuntime::new(binding).unwrap();
        assert!(runtime.capabilities().supports_steering);
        let steer_handle = runtime.steer_handle();
        let req = TurnRequest {
            text: "Start initial task".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };

        let mut steered = false;
        let mut deltas = Vec::new();
        let result = runtime
            .run_turn("conv-steer", None, false, "", &req, &mut |ev| {
                if ev.kind == EventKind::AgentMessageDelta {
                    if let Some(d) = ev.payload.get("delta").and_then(Value::as_str) {
                        deltas.push(d.to_string());
                    }
                    if !steered {
                        steered = true;
                        steer_handle.steer("Switch to tests").unwrap();
                    }
                }
            })
            .unwrap();

        assert!(steered);
        assert_eq!(result.status, TurnStatus::Completed);
        assert_eq!(result.text, "Step 1. Steered!");
        assert_eq!(deltas, vec!["Step 1. ", "Steered!"]);

        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        assert!(recorded_args.contains("--input-format"));
        assert!(recorded_args.contains("--output-format"));
        assert!(recorded_args.contains("stream-json"));

        let stdin_lines: Vec<Value> = std::fs::read_to_string(&stdin_log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(stdin_lines.len(), 2);
        assert_eq!(stdin_lines[0]["type"], "user");
        assert_eq!(stdin_lines[0]["message"]["content"], "Start initial task");
        assert_eq!(stdin_lines[1]["type"], "user");
        assert_eq!(stdin_lines[1]["message"]["content"], "Switch to tests");
    }

    #[cfg(unix)]
    #[test]
    fn active_claude_child_drop_clears_active_pid_and_reaps_group_on_setup_error() {
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let grandchild_file = dir.path().join("grandchild.pid");
        let script = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
            grandchild_file.display()
        );
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);

        let scope_env = ScopeEnvironment {
            systemd_run: None,
            systemctl: None,
            runtime_dir: None,
        };
        let active_pid = Arc::new(Mutex::new(None));
        let active_stdin = Arc::new(Mutex::new(None));
        let steering_active = Arc::new(AtomicBool::new(false));
        let cancelled = AtomicBool::new(false);

        let child = command.spawn().expect("spawn test child");
        let leader_pid = child.id() as libc::pid_t;
        let grandchild_pid: libc::pid_t = {
            let mut active = ActiveClaudeChild::new(
                child,
                1,
                None,
                &scope_env,
                Arc::clone(&active_pid),
                Arc::clone(&active_stdin),
                Arc::clone(&steering_active),
                &cancelled,
            );
            assert_eq!(
                active_pid.lock().unwrap().map(|p| p.pid),
                Some(leader_pid as u32)
            );
            let stdin = active.child_mut().and_then(|c| c.stdin.take()).unwrap();
            *active_stdin.lock().unwrap() = Some(stdin);
            steering_active.store(true, Ordering::SeqCst);

            let wait_for_file = Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(raw) = std::fs::read_to_string(&grandchild_file) {
                    if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                        break pid;
                    }
                }
                assert!(Instant::now() < wait_for_file);
                std::thread::sleep(Duration::from_millis(10));
            }
            // Simulate early error return when `stdout.take()` is `None` (drops `active`).
        };

        assert_eq!(*active_pid.lock().unwrap(), None);
        assert!(active_stdin.lock().unwrap().is_none());
        assert!(!steering_active.load(Ordering::SeqCst));

        let mut status: libc::c_int = 0;
        // SAFETY: waitpid with WNOHANG verifies the leader is already reaped.
        let waited = unsafe { libc::waitpid(leader_pid, &mut status, libc::WNOHANG) };
        assert_eq!(waited, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );

        let wait_dead = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_dead {
            // SAFETY: signal 0 probes existence only.
            if unsafe { libc::kill(grandchild_pid, 0) != 0 } {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: signal 0 probes existence only.
        assert_ne!(unsafe { libc::kill(grandchild_pid, 0) }, 0);
    }

    #[cfg(unix)]
    #[test]
    fn probe_times_out_hanging_stub_and_reads_fast_stub() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let fast = write_fixture_script(dir.path(), "echo '1.2.3 (Claude Code)'");
        let fast_binding = RuntimeBinding {
            runtime_instance_id: "claude-probe-fast".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: fast.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::new(),
        };
        let fast_rt = ClaudeRuntime::new(fast_binding).unwrap();
        let fast_probe = fast_rt.probe_with_timeout(Duration::from_secs(5));
        assert_eq!(fast_probe.state, "ready");
        assert_eq!(
            fast_probe.account.get("cli_version"),
            Some(&json!("1.2.3 (Claude Code)"))
        );

        let hang_dir = tempfile::tempdir().unwrap();
        let pid_file = hang_dir.path().join("claude-hang.pid");
        let hang = write_fixture_script(
            hang_dir.path(),
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let hang_binding = RuntimeBinding {
            runtime_instance_id: "claude-probe-hang".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: hang.to_string_lossy().into_owned(),
            cwd: hang_dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::new(),
        };
        let hang_rt = ClaudeRuntime::new(hang_binding).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(hang_rt.probe_with_timeout(Duration::from_millis(150)));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
            let _ = handle.join();
            panic!("probe_with_timeout did not time out hanging stub promptly");
        }
        let _ = handle.join();
        let probe = outcome.unwrap();
        assert_eq!(probe.state, "unavailable");
        assert_eq!(probe.issue, "claude_version_timeout");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn oom_check_runs_before_stop_unit_and_reports_oom_killed() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let runtime_dir = dir.path().join("xdg-runtime");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&runtime_dir).unwrap();
        // Passive ScopeEnvironment::detect requires $XDG_RUNTIME_DIR/bus to exist.
        std::fs::write(runtime_dir.join("bus"), b"").unwrap();

        let order_log = dir.path().join("systemctl-order.log");
        let stopped_marker = dir.path().join("unit-stopped");

        // Fake systemd-run: skips systemd-run flags up to `--`, then execs the target binary.
        let fake_systemd_run = bin_dir.join("systemd-run");
        {
            let body = r#"while [ "$#" -gt 0 ]; do
    if [ "$1" = "--" ]; then shift; break; fi
    shift
done
exec "$@""#;
            let script = write_fixture_script(&bin_dir, body);
            std::fs::rename(script, &fake_systemd_run).unwrap();
        }

        // Fake systemctl: returns `oom-kill` ONLY if `stop` has NOT been invoked yet,
        // proving `unit_was_oom_killed` executes strictly before `stop_unit`.
        let fake_systemctl = bin_dir.join("systemctl");
        {
            let body = format!(
                r#"printf '%s\n' "$2" >> "{log}"
if [ "$2" = "stop" ]; then
    : > "{stopped}"
    exit 0
fi
if [ "$2" = "show" ]; then
    if [ -f "{stopped}" ]; then
        printf 'success\n'
    else
        printf 'oom-kill\n'
    fi
    exit 0
fi"#,
                log = order_log.display(),
                stopped = stopped_marker.display(),
            );
            let script = write_fixture_script(&bin_dir, &body);
            std::fs::rename(script, &fake_systemctl).unwrap();
        }

        // Fake claude exits abruptly without emitting a result frame (as on kernel OOM kill).
        let fake_claude = write_fixture_script(dir.path(), "exit 137");
        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let binding = RuntimeBinding {
            runtime_instance_id: "claude-oom-test".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: fake_claude.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::from([
                ("use_systemd_scope".to_string(), json!(true)),
                (
                    "env".to_string(),
                    json!({
                        "PATH": path_env,
                        "XDG_RUNTIME_DIR": runtime_dir.to_string_lossy(),
                    }),
                ),
            ]),
        };
        let mut runtime = ClaudeRuntime::new(binding).unwrap();
        let req = TurnRequest {
            text: "trigger oom".to_string(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let err = runtime
            .run_turn("conv-oom", None, false, "", &req, &mut |_| {})
            .unwrap_err();
        assert_eq!(err, RuntimeError::unavailable("oom_killed"));

        let calls: Vec<String> = std::fs::read_to_string(&order_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls,
            vec!["show".to_string(), "stop".to_string()],
            "unit_was_oom_killed (show) must execute strictly before stop_unit (stop)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_escalates_to_sigkill_for_sigterm_ignoring_child() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_fixture_script(
            dir.path(),
            r#"trap '' TERM
echo '{"type":"stream_event","session_id":"cl-term","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ready"}}}'
sleep 30"#,
        );
        let binding = RuntimeBinding {
            runtime_instance_id: "claude-escalate".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: script.to_string_lossy().into_owned(),
            cwd: dir.path().to_string_lossy().into_owned(),
            model_provider: "anthropic".to_string(),
            options: BTreeMap::new(),
        };
        let mut runtime = ClaudeRuntime::new(binding).unwrap();
        let cancel_handle = runtime.cancel_handle();
        let req = TurnRequest {
            text: "hang on sigterm".to_string(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let started = std::time::Instant::now();
        let err = runtime
            .run_turn("conv-esc", None, false, "", &req, &mut |ev| {
                if ev.kind == EventKind::AgentMessageDelta {
                    cancel_handle.request_cancel();
                }
            })
            .unwrap_err();
        assert_eq!(err, RuntimeError::Cancelled);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(6),
            "SIGKILL escalation must unblock a SIGTERM-ignoring child promptly"
        );
    }
}
