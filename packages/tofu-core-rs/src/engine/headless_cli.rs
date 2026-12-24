//! Standalone single-binary headless CLI (`tofu run` & `tofu chat` TUI v2).
//!
//! Runs completely self-contained with zero daemon and zero database by driving
//! [`super::agent_runner::AgentRunner`] in-process over `MemoryStore`,
//! `ProductionToolPort`, `InMemoryContextLedgerPort`,
//! `ShadowGitCheckpointService`, and `ScratchArtifactOffloader`, with optional
//! `--server URL` streaming SSE multi-turn forwarding to a live ToFu server's
//! `/api/v4/agent/run`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;
use tofu_core_utils::network_auth::sync_http::MAX_ERROR_BODY_BYTES;
use tofu_paper::build_runner::toolchain::{subprocess_output_max_bytes, BoundedOutput};

use super::agent_runner::{
    infer_protocol, parse_reasoning_effort, AgentRunner, StandaloneRunConfig,
    VALID_REASONING_EFFORTS,
};
use super::cancel::CancelToken;
use super::context::estimate_messages_tokens;
use super::cost::{estimate_raw_usage_cost_usd, extract_usage_counts, TurnUsageTotals};
use super::jsonl_session::{
    export_atif_trajectory_with_options, utc_rfc3339_now, write_atif_atomic, AtifExportOptions,
    JsonlTreeSession,
};
use super::ports::{ApprovalDecision, ApprovalGatePort, EventSink};
use super::session::SessionOutcome;
use super::settlement::TerminalKind;
use super::tools::checkpoint_git::{
    default_persistent_checkpoint_store_root, ShadowGitCheckpointService, WorkspaceCheckpointPort,
    WorkspaceRewindResult,
};
use super::tools::command::{ProcessGroupReaperGuard, COMMAND_POLL_MS, REAP_GRACE_MS};
use super::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
use super::tools::fs_ops::{resolve_confined_path, workspace_relative_display};
use super::tools::paper_studio::run_bounded_subprocess;
use super::tools::surface::ToolProfile;
use super::types::{Message, Role, ToolCall};

/// Read a single `\n`-terminated line (or until EOF) of at most `max_bytes`
/// bytes into `out`, appending to `out` to match [`BufRead::read_line`].
///
/// Consumes at most `max_bytes + 1` bytes from `reader`. If more than
/// `max_bytes` bytes are read before `\n` or EOF, returns
/// [`io::ErrorKind::InvalidData`] (`"line exceeds maximum length"`) before
/// UTF-8 decoding so a multi-byte UTF-8 sequence split at the boundary is
/// reported as oversize rather than invalid UTF-8. Returns `Ok(0)` at EOF
/// without modifying `out`.
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take((max_bytes as u64).saturating_add(1))
        .read_until(b'\n', &mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "line exceeds maximum length",
        ));
    }
    if buf.is_empty() {
        return Ok(0);
    }
    let text = String::from_utf8(buf).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stream did not contain valid UTF-8: {err}"),
        )
    })?;
    let len = text.len();
    out.push_str(&text);
    Ok(len)
}

/// Read at most `max_bytes` bytes from an HTTP error body and decode lossily.
fn read_error_body_bounded<R: Read>(reader: R, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let _ = reader.take(max_bytes as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Read up to `max_bytes` UTF-8 bytes from `reader` until EOF.
///
/// Consumes at most `max_bytes + 1` bytes and checks oversize before UTF-8
/// decoding so a multi-byte UTF-8 sequence split at the boundary is reported
/// as oversize rather than invalid UTF-8.
fn read_to_string_bounded<R: Read>(reader: R, max_bytes: usize, label: &str) -> io::Result<String> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    String::from_utf8(buf).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} did not contain valid UTF-8: {err}"),
        )
    })
}

fn read_piped_stdin_prompt<R: Read>(reader: R) -> io::Result<Option<String>> {
    let buf = read_to_string_bounded(reader, MAX_FRAME_BODY_BYTES, "stdin")?;
    if buf.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

/// Process-wide exclusion flag ensuring concurrent in-process unit tests do not
/// race on POSIX `sigaction` installation while real `tofu run` / `tofu chat`
/// processes always install the audited `SIGTERM`/`SIGINT` self-pipe handler.
static HEADLESS_SIGNAL_ACTIVE: AtomicBool = AtomicBool::new(false);

pub struct HeadlessSignalGuard {
    #[cfg(any(unix, windows))]
    _inner: Option<super::serve::signals::SignalGuard>,
    owns_slot: bool,
    received_sig: Arc<AtomicI32>,
}

impl HeadlessSignalGuard {
    pub fn install(cancel: &CancelToken) -> Self {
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

    pub fn received_signal(&self) -> Option<i32> {
        let sig = self.received_sig.load(Ordering::SeqCst);
        (sig > 0).then_some(sig)
    }

    pub fn is_sigterm(&self) -> bool {
        #[cfg(any(unix, windows))]
        {
            self.received_signal() == Some(libc::SIGTERM)
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    pub fn signal_reason(&self) -> Option<&'static str> {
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

// ── ANSI Palette, Streaming Markdown Formatter & Colored Diff Renderer ───────

#[derive(Debug, Clone, Copy)]
struct AnsiPalette {
    reset: &'static str,
    bold: &'static str,
    dim: &'static str,
    italic: &'static str,
    cyan: &'static str,
    green: &'static str,
    red: &'static str,
    yellow: &'static str,
    magenta: &'static str,
    blue: &'static str,
    gray: &'static str,
}

impl AnsiPalette {
    const fn new(enabled: bool) -> Self {
        if enabled {
            Self {
                reset: "\x1b[0m",
                bold: "\x1b[1m",
                dim: "\x1b[2m",
                italic: "\x1b[3m",
                cyan: "\x1b[36m",
                green: "\x1b[32m",
                red: "\x1b[31m",
                yellow: "\x1b[33m",
                magenta: "\x1b[35m",
                blue: "\x1b[34m",
                gray: "\x1b[90m",
            }
        } else {
            Self {
                reset: "",
                bold: "",
                dim: "",
                italic: "",
                cyan: "",
                green: "",
                red: "",
                yellow: "",
                magenta: "",
                blue: "",
                gray: "",
            }
        }
    }
}

fn is_code_keyword(lang: &str, word: &str) -> bool {
    let lang_l = lang.to_ascii_lowercase();
    match lang_l.as_str() {
        "rs" | "rust" => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "match"
                | "if"
                | "else"
                | "for"
                | "while"
                | "loop"
                | "return"
                | "use"
                | "mod"
                | "const"
                | "static"
                | "async"
                | "await"
                | "where"
                | "type"
                | "self"
                | "Self"
                | "true"
                | "false"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
        ),
        "ts" | "tsx" | "js" | "jsx" | "typescript" | "javascript" => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "export"
                | "import"
                | "from"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "switch"
                | "case"
                | "async"
                | "await"
                | "class"
                | "interface"
                | "type"
                | "true"
                | "false"
                | "null"
                | "undefined"
                | "new"
                | "try"
                | "catch"
        ),
        "py" | "python" => matches!(
            word,
            "def"
                | "class"
                | "import"
                | "from"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "with"
                | "as"
                | "try"
                | "except"
                | "async"
                | "await"
                | "True"
                | "False"
                | "None"
                | "yield"
                | "in"
                | "not"
                | "and"
                | "or"
        ),
        "sh" | "bash" | "zsh" | "shell" => matches!(
            word,
            "if" | "then"
                | "else"
                | "fi"
                | "for"
                | "do"
                | "done"
                | "while"
                | "case"
                | "esac"
                | "export"
                | "local"
                | "return"
                | "set"
                | "exit"
        ),
        "sql" => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "UPDATE"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "ON"
                | "AND"
                | "OR"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "LIMIT"
                | "VALUES"
                | "SET"
        ),
        _ => matches!(
            word,
            "fn" | "def"
                | "func"
                | "function"
                | "let"
                | "const"
                | "var"
                | "pub"
                | "struct"
                | "class"
                | "enum"
                | "impl"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "match"
                | "switch"
                | "import"
                | "export"
                | "async"
                | "await"
                | "true"
                | "false"
                | "null"
                | "None"
        ),
    }
}

fn highlight_code_line(lang: &str, line: &str, pal: &AnsiPalette) -> String {
    if pal.reset.is_empty() {
        return line.to_owned();
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("-- ") {
        return format!("{}{line}{}", pal.gray, pal.reset);
    }
    let mut out = String::with_capacity(line.len() + 32);
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Line comment start
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            out.push_str(pal.gray);
            out.push_str(&line[i..]);
            out.push_str(pal.reset);
            break;
        }
        // Quoted string literal
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(pal.green);
            out.push_str(&line[start..i]);
            out.push_str(pal.reset);
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if is_code_keyword(lang, word) {
                out.push_str(pal.magenta);
                out.push_str(word);
                out.push_str(pal.reset);
            } else {
                out.push_str(word);
            }
            continue;
        }
        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            out.push_str(pal.yellow);
            out.push_str(&line[start..i]);
            out.push_str(pal.reset);
            continue;
        }
        // Copy one valid UTF-8 scalar cleanly
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn format_inline_markdown(line: &str, pal: &AnsiPalette) -> String {
    if pal.reset.is_empty() {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut in_code = false;
    let mut in_bold = false;
    while i < chars.len() {
        if chars[i] == '`' {
            in_code = !in_code;
            if in_code {
                out.push_str(pal.cyan);
            } else {
                out.push_str(pal.reset);
                if in_bold {
                    out.push_str(pal.bold);
                }
            }
            out.push('`');
            i += 1;
            continue;
        }
        if !in_code && i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            in_bold = !in_bold;
            if in_bold {
                out.push_str(pal.bold);
            } else {
                out.push_str(pal.reset);
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    if in_code || in_bold {
        out.push_str(pal.reset);
    }
    out
}

/// Incremental streaming ANSI Markdown & code-block syntax highlighter.
///
/// When `color` is `false` (non-TTY / `NO_COLOR`), passes every chunk through
/// verbatim with zero escape sequences.
pub struct MarkdownStreamFormatter {
    pal: AnsiPalette,
    color: bool,
    in_code_fence: bool,
    fence_lang: String,
    line_buf: String,
}

impl MarkdownStreamFormatter {
    pub fn new(color: bool) -> Self {
        Self {
            pal: AnsiPalette::new(color),
            color,
            in_code_fence: false,
            fence_lang: String::new(),
            line_buf: String::new(),
        }
    }

    fn format_complete_line(&mut self, line: &str) -> String {
        let trimmed = line.trim_start();
        if let Some(after_fence) = trimmed.strip_prefix("```") {
            if !self.in_code_fence {
                self.in_code_fence = true;
                self.fence_lang = after_fence.trim().to_owned();
                let label = if self.fence_lang.is_empty() {
                    "code".to_owned()
                } else {
                    self.fence_lang.clone()
                };
                return format!(
                    "{}┌─ {label} ─────────────────────────{}",
                    self.pal.gray, self.pal.reset
                );
            } else {
                self.in_code_fence = false;
                self.fence_lang.clear();
                return format!(
                    "{}└──────────────────────────────────{}",
                    self.pal.gray, self.pal.reset
                );
            }
        }
        if self.in_code_fence {
            let highlighted = highlight_code_line(&self.fence_lang, line, &self.pal);
            return format!("{}│{} {highlighted}", self.pal.gray, self.pal.reset);
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            return format!(
                "{}{}{}{}",
                self.pal.bold,
                self.pal.cyan,
                format_inline_markdown(rest, &self.pal),
                self.pal.reset
            );
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            return format!(
                "{}{}{}{}",
                self.pal.bold,
                self.pal.blue,
                format_inline_markdown(rest, &self.pal),
                self.pal.reset
            );
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            return format!(
                "{}{}{}{}",
                self.pal.bold,
                self.pal.cyan,
                format_inline_markdown(rest, &self.pal),
                self.pal.reset
            );
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            return format!(
                "{}│ {}{}{}",
                self.pal.gray,
                self.pal.italic,
                format_inline_markdown(rest, &self.pal),
                self.pal.reset
            );
        }
        let leading_ws = &line[..line.len() - trimmed.len()];
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            return format!(
                "{leading_ws}{}•{} {}",
                self.pal.cyan,
                self.pal.reset,
                format_inline_markdown(rest, &self.pal)
            );
        }
        format_inline_markdown(line, &self.pal)
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if !self.color {
            return chunk.to_owned();
        }
        self.line_buf.push_str(chunk);
        let mut out = String::new();
        while let Some(nl_pos) = self.line_buf.find('\n') {
            let line: String = self.line_buf.drain(..=nl_pos).collect();
            let without_nl = line.trim_end_matches('\n').trim_end_matches('\r');
            out.push_str(&self.format_complete_line(without_nl));
            out.push('\n');
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if !self.color || self.line_buf.is_empty() {
            return String::new();
        }
        let trailing = std::mem::take(&mut self.line_buf);
        self.format_complete_line(trailing.trim_end_matches('\r'))
    }
}

/// Colorize a unified diff (`git diff-tree -r -p` / `workspace_diff`) for TTY
/// terminals while returning untouched plain text when `color == false`.
pub fn render_colored_unified_diff(diff_text: &str, color: bool) -> String {
    if !color {
        return diff_text.to_owned();
    }
    let pal = AnsiPalette::new(true);
    let mut out = String::with_capacity(diff_text.len() + 64);
    for (idx, line) in diff_text.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("# ")
        {
            out.push_str(pal.bold);
            out.push_str(pal.cyan);
            out.push_str(line);
            out.push_str(pal.reset);
        } else if line.starts_with("@@ ") {
            out.push_str(pal.magenta);
            out.push_str(line);
            out.push_str(pal.reset);
        } else if line.starts_with('+') {
            out.push_str(pal.green);
            out.push_str(line);
            out.push_str(pal.reset);
        } else if line.starts_with('-') {
            out.push_str(pal.red);
            out.push_str(line);
            out.push_str(pal.reset);
        } else {
            out.push_str(pal.dim);
            out.push_str(line);
            out.push_str(pal.reset);
        }
    }
    out
}

/// Render a colored inline unified diff preview for `edit_file` / `multi_edit` /
/// `write_file` tool calls directly from their JSON arguments.
pub fn render_edit_file_inline_diff(
    tool_name: &str,
    tool_args_json: &str,
    color: bool,
) -> Option<String> {
    let val: Value = serde_json::from_str(tool_args_json).ok()?;
    let pal = AnsiPalette::new(color);
    let mut out = String::new();

    if tool_name == "write_file" {
        let path = val
            .get("path")
            .or_else(|| val.get("file_path"))
            .and_then(Value::as_str)?;
        let content = val.get("content").and_then(Value::as_str).unwrap_or("");
        let line_count = content.lines().count();
        out.push_str(&format!(
            "  {}┌─ write {path} (+{line_count} lines){}\n",
            pal.cyan, pal.reset
        ));
        for line in content.lines().take(12) {
            out.push_str(&format!("  {}+ {line}{}\n", pal.green, pal.reset));
        }
        if line_count > 12 {
            out.push_str(&format!(
                "  {}… ({} more lines){}\n",
                pal.gray,
                line_count - 12,
                pal.reset
            ));
        }
        return Some(out);
    }

    if !matches!(tool_name, "edit_file" | "multi_edit") {
        return None;
    }

    let default_path = val
        .get("path")
        .or_else(|| val.get("file_path"))
        .and_then(Value::as_str)
        .unwrap_or("file");

    let mut hunks: Vec<(&str, &str, &str)> = Vec::new();
    if let Some(edits) = val.get("edits").and_then(Value::as_array) {
        for item in edits {
            let p = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
                .unwrap_or(default_path);
            let old = item
                .get("target")
                .or_else(|| item.get("old_text"))
                .or_else(|| item.get("old_string"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let new = item
                .get("replacement")
                .or_else(|| item.get("new_text"))
                .or_else(|| item.get("new_string"))
                .and_then(Value::as_str)
                .unwrap_or("");
            hunks.push((p, old, new));
        }
    } else {
        let old = val
            .get("target")
            .or_else(|| val.get("old_text"))
            .or_else(|| val.get("old_string"))
            .and_then(Value::as_str)?;
        let new = val
            .get("replacement")
            .or_else(|| val.get("new_text"))
            .or_else(|| val.get("new_string"))
            .and_then(Value::as_str)?;
        hunks.push((default_path, old, new));
    }

    if hunks.is_empty() {
        return None;
    }
    for (path, old, new) in hunks {
        out.push_str(&format!("  {}┌─ diff {path}{}\n", pal.cyan, pal.reset));
        for line in old.lines() {
            out.push_str(&format!("  {}- {line}{}\n", pal.red, pal.reset));
        }
        for line in new.lines() {
            out.push_str(&format!("  {}+ {line}{}\n", pal.green, pal.reset));
        }
    }
    Some(out)
}

// ── Session Telemetry & Compact Bottom Status Bar ────────────────────────────

#[derive(Debug, Clone)]
pub struct ChatStatusMetrics {
    pub model: String,
    pub reasoning: Option<String>,
    pub context_window: u64,
    pub last_prompt_tokens: u64,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub total_cost_usd: f64,
    pub rounds: u32,
}

impl ChatStatusMetrics {
    pub fn new(model: String, reasoning: Option<String>, context_window: u64) -> Self {
        Self {
            model,
            reasoning,
            context_window: context_window.max(1),
            last_prompt_tokens: 0,
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_write_tokens: 0,
            total_reasoning_tokens: 0,
            total_cost_usd: 0.0,
            rounds: 0,
        }
    }

    pub fn record_raw_usage(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        let counts = extract_usage_counts(usage);
        let cost = estimate_raw_usage_cost_usd(&self.model, usage);
        if counts.input_tokens > 0 {
            self.last_prompt_tokens = counts.input_tokens;
        }
        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(counts.input_tokens);
        self.total_completion_tokens = self
            .total_completion_tokens
            .saturating_add(counts.output_tokens);
        self.total_cache_read_tokens = self
            .total_cache_read_tokens
            .saturating_add(counts.cache_read_tokens);
        self.total_cache_write_tokens = self
            .total_cache_write_tokens
            .saturating_add(counts.cache_write_tokens);
        self.total_reasoning_tokens = self
            .total_reasoning_tokens
            .saturating_add(counts.thinking_tokens);
        self.total_cost_usd += cost;
        self.rounds = self.rounds.saturating_add(1);
    }

    pub fn record_round_usage_event(&mut self, event: &Value) {
        if let Some(usage) = event.get("usage").filter(|v| v.is_object()) {
            self.record_raw_usage(usage);
            return;
        }
        let input = event
            .get("inputTokens")
            .or_else(|| event.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = event
            .get("outputTokens")
            .or_else(|| event.get("completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read = event
            .get("cacheReadTokens")
            .or_else(|| event.get("cache_read_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = event
            .get("cacheWriteTokens")
            .or_else(|| event.get("cache_write_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let thinking = event
            .get("thinkingTokens")
            .or_else(|| event.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cost = event
            .get("costUsd")
            .or_else(|| event.get("cost_usd"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if input == 0 && output == 0 && cache_read == 0 && cost == 0.0 {
            return;
        }
        if input > 0 {
            self.last_prompt_tokens = input;
        }
        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(input);
        self.total_completion_tokens = self.total_completion_tokens.saturating_add(output);
        self.total_cache_read_tokens = self.total_cache_read_tokens.saturating_add(cache_read);
        self.total_cache_write_tokens = self.total_cache_write_tokens.saturating_add(cache_write);
        self.total_reasoning_tokens = self.total_reasoning_tokens.saturating_add(thinking);
        self.total_cost_usd += cost;
        self.rounds = self.rounds.saturating_add(1);
    }

    pub fn record_turn_totals(&mut self, totals: &TurnUsageTotals) {
        if totals.rounds == 0 && totals.input_tokens == 0 && totals.output_tokens == 0 {
            return;
        }
        if totals.input_tokens > 0 && self.last_prompt_tokens == 0 {
            self.last_prompt_tokens = totals.input_tokens / u64::from(totals.rounds.max(1));
        }
        if self.rounds == 0 {
            self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(totals.input_tokens);
            self.total_completion_tokens = self
                .total_completion_tokens
                .saturating_add(totals.output_tokens);
            self.total_cache_read_tokens = self
                .total_cache_read_tokens
                .saturating_add(totals.cache_read_tokens);
            self.total_cache_write_tokens = self
                .total_cache_write_tokens
                .saturating_add(totals.cache_write_tokens);
            self.total_reasoning_tokens = self
                .total_reasoning_tokens
                .saturating_add(totals.thinking_tokens);
            self.total_cost_usd += totals.estimated_cost_usd;
            self.rounds = self.rounds.saturating_add(totals.rounds);
        }
    }

    pub fn context_pct(&self, history_estimated_tokens: u64) -> f64 {
        let active_tokens = if self.last_prompt_tokens > 0 {
            self.last_prompt_tokens.max(history_estimated_tokens)
        } else {
            history_estimated_tokens
        };
        ((active_tokens as f64) / (self.context_window.max(1) as f64) * 100.0).clamp(0.0, 999.0)
    }

    pub fn cache_hit_pct(&self) -> f64 {
        if self.total_prompt_tokens == 0 {
            0.0
        } else {
            ((self.total_cache_read_tokens as f64) / (self.total_prompt_tokens as f64) * 100.0)
                .clamp(0.0, 100.0)
        }
    }

    pub fn format_status_bar(&self, history_estimated_tokens: u64, color: bool) -> String {
        let pal = AnsiPalette::new(color);
        let reasoning = self.reasoning.as_deref().unwrap_or("default");
        let ctx_pct = self.context_pct(history_estimated_tokens);
        let cache_pct = self.cache_hit_pct();
        let ctx_color = if ctx_pct >= 80.0 {
            pal.red
        } else if ctx_pct >= 60.0 {
            pal.yellow
        } else {
            pal.green
        };
        format!(
            "{}[{}{}{} │ reasoning:{}{}{} │ ctx {}{:.0}%{} │ cache {}{:.0}%{} │ {}${:.4}{}]{}",
            pal.gray,
            pal.cyan,
            self.model,
            pal.gray,
            pal.magenta,
            reasoning,
            pal.gray,
            ctx_color,
            ctx_pct,
            pal.gray,
            pal.green,
            cache_pct,
            pal.gray,
            pal.yellow,
            self.total_cost_usd,
            pal.gray,
            pal.reset,
        )
    }

    pub fn format_cost_report(&self, history_estimated_tokens: u64) -> String {
        format!(
            "Session Cost & Usage\n  model:            {}\n  reasoning:        {}\n  rounds:           {}\n  prompt_tokens:    {} (cached: {} | {:.1}% hit)\n  cache_write:      {}\n  completion_tokens:{} (reasoning: {})\n  context_usage:    ~{:.1}% of {} window\n  estimated_cost:   ${:.6}",
            self.model,
            self.reasoning.as_deref().unwrap_or("default"),
            self.rounds,
            self.total_prompt_tokens,
            self.total_cache_read_tokens,
            self.cache_hit_pct(),
            self.total_cache_write_tokens,
            self.total_completion_tokens,
            self.total_reasoning_tokens,
            self.context_pct(history_estimated_tokens),
            self.context_window,
            self.total_cost_usd,
        )
    }
}

// ── Slash Command Menu & Fuzzy `@path` Workspace File Injection ──────────────

#[derive(Debug, Clone, Copy)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/diff",
        args: "[NODE [TO_NODE]]",
        description: "Show real net workspace diff from a session node or checkpoint",
    },
    SlashCommandSpec {
        name: "/rewind",
        args: "<NODE>",
        description: "Atomically restore workspace files and switch active session node",
    },
    SlashCommandSpec {
        name: "/tree",
        args: "[NODE] [--sync-workspace|--no-sync]",
        description: "Display session tree or switch active branch (optionally syncing files)",
    },
    SlashCommandSpec {
        name: "/fork",
        args: "[NODE]",
        description: "Fork current branch (or NODE) into an independent session file",
    },
    SlashCommandSpec {
        name: "/plan",
        args: "[on|off|status]",
        description: "Toggle read-only Plan Mode (disables workspace-mutating tools)",
    },
    SlashCommandSpec {
        name: "/mcp",
        args: "[reload]",
        description: "Show discovered .mcp.json servers/tools or reload connections",
    },
    SlashCommandSpec {
        name: "/hooks",
        args: "[reload]",
        description: "Show loaded .tofu/hooks.json lifecycle rules or reload from disk",
    },
    SlashCommandSpec {
        name: "/compact",
        args: "",
        description: "Compact older history via tofu-compaction structured summary",
    },
    SlashCommandSpec {
        name: "/model",
        args: "[MODEL]",
        description: "Show or switch active model",
    },
    SlashCommandSpec {
        name: "/profile",
        args: "[minimal|coding|full]",
        description: "Show or switch tool profile",
    },
    SlashCommandSpec {
        name: "/reasoning",
        args: "[LEVEL|clear]",
        description: "Show, switch, or clear reasoning effort",
    },
    SlashCommandSpec {
        name: "/cost",
        args: "",
        description: "Show cumulative token usage, cache hit rate, context %, and cost",
    },
    SlashCommandSpec {
        name: "/session",
        args: "",
        description: "Show session ID, JSONL path, active leaf, and checkpoint",
    },
    SlashCommandSpec {
        name: "/clear",
        args: "",
        description: "Start a clean branch in the append-only session tree",
    },
    SlashCommandSpec {
        name: "/help",
        args: "",
        description: "Show interactive commands and keybindings",
    },
    SlashCommandSpec {
        name: "/exit",
        args: "",
        description: "Quit interactive chat",
    },
];

pub fn complete_slash_commands(prefix: &str) -> Vec<&'static SlashCommandSpec> {
    let trimmed = prefix.trim();
    if !trimmed.starts_with('/') {
        return Vec::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&lower))
        .collect()
}

fn build_workspace_ls_files_command(workspace: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["ls-files", "--cached", "--others", "--exclude-standard"]);
    cmd
}

fn collect_workspace_files_via_git_bounded(
    workspace: &Path,
    timeout: Duration,
    max_stream_bytes: usize,
) -> Option<Vec<String>> {
    let mut cmd = build_workspace_ls_files_command(workspace);
    let out = run_bounded_subprocess(
        &mut cmd,
        timeout,
        max_stream_bytes,
        "headless_cli_git_ls_files",
    )
    .ok()?;
    if !out.status.success() || out.stdout_truncated {
        return None;
    }
    let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    Some(files)
}

/// Collect workspace-relative file paths for `@path` fuzzy completion,
/// preferring `git ls-files` inside Git repos (fast on FUSE mounts) and falling
/// back to a bounded walk skipping `.git`/`target`/`node_modules`/`.venv`.
pub fn collect_workspace_files(workspace: &Path) -> Vec<String> {
    collect_workspace_files_bounded(
        workspace,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
    )
}

fn collect_workspace_files_bounded(
    workspace: &Path,
    timeout: Duration,
    max_stream_bytes: usize,
) -> Vec<String> {
    if workspace.join(".git").exists() {
        if let Some(files) =
            collect_workspace_files_via_git_bounded(workspace, timeout, max_stream_bytes)
        {
            return files;
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![workspace.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if matches!(
                name,
                ".git" | "target" | "node_modules" | ".venv" | "__pycache__"
            ) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(workspace) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// Fuzzy-rank workspace paths matching `query` (exact basename > prefix >
/// substring > subsequence).
pub fn fuzzy_match_workspace_paths(query: &str, files: &[String]) -> Vec<String> {
    let q = query.trim().trim_start_matches("./").to_ascii_lowercase();
    if q.is_empty() {
        return files.to_vec();
    }
    let mut scored: Vec<(u8, usize, &String)> = Vec::new();
    for path in files {
        let lower = path.to_ascii_lowercase();
        let basename = lower.rsplit('/').next().unwrap_or(&lower);
        if basename == q || lower == q {
            scored.push((0, path.len(), path));
        } else if basename.starts_with(&q) || lower.starts_with(&q) {
            scored.push((1, path.len(), path));
        } else if lower.contains(&q) {
            scored.push((2, path.len(), path));
        } else {
            // Ordered subsequence match
            let mut q_chars = q.chars();
            let mut target = q_chars.next();
            for ch in lower.chars() {
                if Some(ch) == target {
                    target = q_chars.next();
                    if target.is_none() {
                        break;
                    }
                }
            }
            if target.is_none() {
                scored.push((3, path.len(), path));
            }
        }
    }
    scored.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    scored.into_iter().map(|(_, _, p)| p.clone()).collect()
}

/// Expand `@path/to/file` workspace references inside user input into confined
/// `<attached_file path="...">` context blocks, returning `(expanded_prompt,
/// attached_relative_paths)`. Email-like tokens (`foo@bar.com`) and escaping
/// paths (`@../etc/passwd`, `@.git/config`) are safely ignored.
pub fn expand_at_file_references(input: &str, workspace: &Path) -> (String, Vec<String>) {
    let canonical_ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut attached: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut blocks: Vec<String> = Vec::new();

    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'')
            {
                end += 1;
            }
            let raw = input[start..end].trim_end_matches(['.', ':', '?', '!']);
            if !raw.is_empty() && !raw.contains(".git") {
                if let Ok(resolved) = resolve_confined_path(workspace, raw) {
                    let rel = workspace_relative_display(&canonical_ws, &resolved);
                    if !rel.contains(".git") && !seen.contains(&rel) {
                        if let Ok(content) =
                            read_regular_nofollow_to_string_bounded(&resolved, MAX_FRAME_BODY_BYTES)
                        {
                            seen.insert(rel.clone());
                            attached.push(rel.clone());
                            blocks.push(format!(
                                "<attached_file path=\"{rel}\">\n{content}\n</attached_file>"
                            ));
                        }
                    }
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }

    if blocks.is_empty() {
        (input.to_owned(), attached)
    } else {
        (format!("{input}\n\n{}", blocks.join("\n\n")), attached)
    }
}

// ── Streaming Event Sinks (NDJSON & Interactive TUI v2) ──────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Text,
    Json,
}

/// Real-time structured NDJSON event sink for `tofu run --mode json`.
struct NdjsonEventSink {
    out: Mutex<io::Stdout>,
    seen_tool_ends: Mutex<HashSet<String>>,
}

impl NdjsonEventSink {
    fn new() -> Self {
        Self {
            out: Mutex::new(io::stdout()),
            seen_tool_ends: Mutex::new(HashSet::new()),
        }
    }

    // The engine can emit a display result before tool_complete. Only a
    // terminal result may claim the call ID, and it often carries just status.
    fn tool_end(&self, event: &Value) -> Option<Value> {
        let is_error = event
            .get("isError")
            .or_else(|| event.get("is_error"))
            .and_then(Value::as_bool)
            .or_else(|| match event.get("status").and_then(Value::as_str) {
                Some("error" | "rejected" | "aborted") => Some(true),
                Some("done") => Some(false),
                _ if event["type"] == "tool_result" => None,
                _ => Some(false),
            })?;
        let call_id_val = event
            .get("toolCallId")
            .or_else(|| event.get("call_id"))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(cid) = call_id_val.as_str().filter(|s| !s.is_empty()) {
            if let Ok(mut seen) = self.seen_tool_ends.lock() {
                if !seen.insert(cid.to_owned()) {
                    return None;
                }
            }
        }
        Some(json!({
            "type": "tool_end",
            "timestamp": utc_rfc3339_now(),
            "tool": event
                .get("toolName")
                .or_else(|| event.get("tool"))
                .or_else(|| event.get("name"))
                .cloned()
                .unwrap_or(Value::Null),
            "call_id": call_id_val,
            "is_error": is_error,
        }))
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
                if let Some(think) = event
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    json!({
                        "type": "thinking_delta",
                        "timestamp": utc_rfc3339_now(),
                        "text": think,
                    })
                } else {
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
            "tool_end" | "tool_result" | "tool_complete" => {
                let Some(end) = self.tool_end(event) else {
                    return;
                };
                end
            }
            "round_usage" | "usage" => json!({
                "type": "usage",
                "timestamp": utc_rfc3339_now(),
                "usage": event.get("usage").cloned().unwrap_or_else(|| event.clone()),
            }),
            _ => return,
        };
        self.emit_line(&mapped);
    }
}

struct ActiveToolInfo {
    name: String,
    query: String,
    args_json: String,
    started_at: Instant,
}

struct TuiStreamInner {
    md: MarkdownStreamFormatter,
    pal: AnsiPalette,
    color: bool,
    is_tty: bool,
    show_tools: bool,
    streamed_any_text: bool,
    active_tools: HashMap<String, ActiveToolInfo>,
    completed_ids: HashSet<String>,
    spinner_stop: Option<Arc<AtomicBool>>,
    spinner_handle: Option<thread::JoinHandle<()>>,
    approval_paused: Arc<AtomicBool>,
}

impl TuiStreamInner {
    fn stop_spinner(&mut self) {
        if let Some(flag) = self.spinner_stop.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(handle) = self.spinner_handle.take() {
            let _ = handle.join();
        }
        if self.is_tty {
            let mut err = io::stderr();
            let _ = write!(err, "\r\x1b[2K");
            let _ = err.flush();
        }
    }

    fn start_spinner(&mut self, label: String, started_at: Instant) {
        self.stop_spinner();
        if !self.is_tty || !self.show_tools {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&self.approval_paused);
        let pal = self.pal;
        let handle = thread::spawn(move || {
            const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut idx = 0usize;
            while !stop_bg.load(Ordering::Acquire) {
                if !paused_bg.load(Ordering::Acquire) {
                    let elapsed = started_at.elapsed().as_secs_f64();
                    let frame = FRAMES[idx % FRAMES.len()];
                    idx = idx.wrapping_add(1);
                    let mut err = io::stderr();
                    let _ = write!(
                        err,
                        "\r\x1b[2K{}{frame}{} {label} {}({elapsed:.1}s){}",
                        pal.cyan, pal.reset, pal.gray, pal.reset
                    );
                    let _ = err.flush();
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        self.spinner_stop = Some(stop);
        self.spinner_handle = Some(handle);
    }

    fn flush_markdown_tail(&mut self) {
        let tail = self.md.finish();
        if !tail.is_empty() {
            let mut out = io::stdout();
            let _ = out.write_all(tail.as_bytes());
            let _ = out.flush();
        }
    }
}

/// Real-time streaming terminal renderer for `tofu chat` (TUI v2) and `tofu run --mode text`.
struct TuiStreamSink {
    inner: Mutex<TuiStreamInner>,
    status: Option<Arc<Mutex<ChatStatusMetrics>>>,
}

impl TuiStreamSink {
    fn new(
        show_tools: bool,
        is_tty: bool,
        color: bool,
        status: Option<Arc<Mutex<ChatStatusMetrics>>>,
        approval_paused: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner: Mutex::new(TuiStreamInner {
                md: MarkdownStreamFormatter::new(color),
                pal: AnsiPalette::new(color),
                color,
                is_tty,
                show_tools,
                streamed_any_text: false,
                active_tools: HashMap::new(),
                completed_ids: HashSet::new(),
                spinner_stop: None,
                spinner_handle: None,
                approval_paused,
            }),
            status,
        }
    }

    fn streamed_text(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.streamed_any_text)
            .unwrap_or(false)
    }

    fn finish(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.stop_spinner();
            guard.flush_markdown_tail();
        }
    }
}

impl Drop for TuiStreamSink {
    fn drop(&mut self) {
        self.finish();
    }
}

impl EventSink for TuiStreamSink {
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
                        if let Ok(mut guard) = self.inner.lock() {
                            guard.stop_spinner();
                            guard.streamed_any_text = true;
                            let formatted = guard.md.push(text);
                            if !formatted.is_empty() {
                                let mut out = io::stdout();
                                let _ = out.write_all(formatted.as_bytes());
                                let _ = out.flush();
                            }
                        }
                    }
                }
            }
            "tool_start" => {
                if let Ok(mut guard) = self.inner.lock() {
                    if !guard.show_tools {
                        return;
                    }
                    guard.flush_markdown_tail();
                    let call_id = event
                        .get("toolCallId")
                        .or_else(|| event.get("call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let tool = event
                        .get("toolName")
                        .or_else(|| event.get("tool"))
                        .or_else(|| event.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned();
                    let query = event
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let args_json = event
                        .get("toolArgs")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let started_at = Instant::now();
                    let clipped_query: String = query.chars().take(96).collect();
                    let label = if clipped_query.is_empty() {
                        tool.clone()
                    } else {
                        format!("{tool} {clipped_query}")
                    };
                    if !call_id.is_empty() {
                        guard.active_tools.insert(
                            call_id,
                            ActiveToolInfo {
                                name: tool.clone(),
                                query: clipped_query.clone(),
                                args_json,
                                started_at,
                            },
                        );
                    }
                    if guard.is_tty {
                        guard.start_spinner(label, started_at);
                    } else {
                        let mut err = io::stderr();
                        if clipped_query.is_empty() {
                            let _ = writeln!(err, "\n[{tool}]");
                        } else {
                            let _ = writeln!(err, "\n[{tool}: {clipped_query}]");
                        }
                        let _ = err.flush();
                    }
                }
            }
            "tool_complete" | "tool_end" => {
                if let Ok(mut guard) = self.inner.lock() {
                    if !guard.show_tools {
                        return;
                    }
                    let call_id = event
                        .get("toolCallId")
                        .or_else(|| event.get("call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !call_id.is_empty() && !guard.completed_ids.insert(call_id.clone()) {
                        return;
                    }
                    guard.stop_spinner();
                    let info = if !call_id.is_empty() {
                        guard.active_tools.remove(&call_id)
                    } else {
                        None
                    };
                    let tool = event
                        .get("toolName")
                        .or_else(|| event.get("tool"))
                        .or_else(|| event.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| info.as_ref().map(|i| i.name.clone()))
                        .unwrap_or_else(|| "tool".to_owned());
                    let query = info
                        .as_ref()
                        .map(|i| i.query.clone())
                        .or_else(|| {
                            event
                                .get("query")
                                .and_then(Value::as_str)
                                .map(|s| s.chars().take(96).collect())
                        })
                        .unwrap_or_default();
                    let is_error = event
                        .get("isError")
                        .or_else(|| event.get("is_error"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let elapsed_s = match (
                        event.get("tStart").and_then(Value::as_f64),
                        event.get("tEnd").and_then(Value::as_f64),
                    ) {
                        (Some(s), Some(e)) if e >= s => (e - s) / 1000.0,
                        _ => info
                            .as_ref()
                            .map_or(0.0, |i| i.started_at.elapsed().as_secs_f64()),
                    };
                    let pal = guard.pal;
                    let (icon, icon_color) = if is_error {
                        ("✗", pal.red)
                    } else {
                        ("✓", pal.green)
                    };
                    let mut err = io::stderr();
                    if query.is_empty() {
                        let _ = writeln!(
                            err,
                            "{icon_color}{icon}{} {}{tool}{} {}({elapsed_s:.2}s){}",
                            pal.reset, pal.bold, pal.reset, pal.gray, pal.reset
                        );
                    } else {
                        let _ = writeln!(
                            err,
                            "{icon_color}{icon}{} {}{tool}{} {query} {}({elapsed_s:.2}s){}",
                            pal.reset, pal.bold, pal.reset, pal.gray, pal.reset
                        );
                    }
                    if !is_error {
                        if let Some(args_json) = info
                            .as_ref()
                            .map(|i| i.args_json.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            if let Some(diff_preview) =
                                render_edit_file_inline_diff(&tool, args_json, guard.color)
                            {
                                let _ = write!(err, "{diff_preview}");
                            }
                        }
                    }
                    let _ = err.flush();
                }
            }
            "round_usage" | "usage" => {
                if let Some(status) = &self.status {
                    if let Ok(mut metrics) = status.lock() {
                        metrics.record_round_usage_event(event);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Interactive terminal approval gate for `tofu chat --approve`.
struct TerminalApprovalGate {
    always_allow: AtomicBool,
    require_tools: HashSet<String>,
    approval_paused: Arc<AtomicBool>,
}

impl TerminalApprovalGate {
    fn new(approval_paused: Arc<AtomicBool>) -> Self {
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
            approval_paused,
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
        self.approval_paused.store(true, Ordering::Release);
        let decision = (|| {
            let preview: String = call.arguments.chars().take(180).collect();
            let mut err = io::stderr();
            let _ = write!(
                err,
                "\r\x1b[2K\nApprove `{}` ({preview})? [y/N/a(lways)]: ",
                call.name
            );
            let _ = err.flush();
            let mut line = String::new();
            if let Err(err) =
                read_line_bounded(&mut io::stdin().lock(), &mut line, MAX_FRAME_BODY_BYTES)
            {
                return ApprovalDecision::Denied(if err.kind() == io::ErrorKind::InvalidData {
                    format!("interactive approval input rejected: {err}")
                } else {
                    "interactive approval stdin closed".into()
                });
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
        })();
        self.approval_paused.store(false, Ordering::Release);
        decision
    }
}

// ── POSIX Raw-Mode Interactive Editor & Turn Escape Watcher ──────────────────

#[cfg(unix)]
struct RawModeGuard {
    fd: libc::c_int,
    original: libc::termios,
    bracketed_paste: bool,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter(keep_isig: bool, bracketed_paste: bool) -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
        if !keep_isig {
            raw.c_lflag &= !libc::ISIG;
        }
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if bracketed_paste {
            let mut err = io::stderr();
            let _ = err.write_all(b"\x1b[?2004h");
            let _ = err.flush();
        }
        Ok(Self {
            fd,
            original,
            bracketed_paste,
        })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.bracketed_paste {
            let mut err = io::stderr();
            let _ = err.write_all(b"\x1b[?2004l");
            let _ = err.flush();
        }
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.original);
        }
    }
}

/// Watches for `Esc` (or `Ctrl-C`) during an active TTY turn without blocking
/// stdin permanently, cancelling only the single active turn's [`CancelToken`].
struct TurnEscCancelGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TurnEscCancelGuard {
    fn start(
        is_tty: bool,
        cancel: &CancelToken,
        approval_paused: Arc<AtomicBool>,
        has_approval_gate: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        if is_tty && !has_approval_gate {
            let stop_bg = Arc::clone(&stop);
            let cancel_bg = cancel.clone();
            let paused_bg = approval_paused;
            let handle = thread::spawn(move || {
                let Ok(_raw) = RawModeGuard::enter(true, false) else {
                    return;
                };
                let mut pfd = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let mut byte = [0u8; 1];
                while !stop_bg.load(Ordering::Acquire) && !cancel_bg.is_cancelled() {
                    if paused_bg.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                        let n =
                            unsafe { libc::read(libc::STDIN_FILENO, byte.as_mut_ptr().cast(), 1) };
                        if n == 1 {
                            match byte[0] {
                                0x03 => {
                                    cancel_bg.cancel("sigint");
                                    break;
                                }
                                0x1b => {
                                    // Bare Esc cancels the current turn; drain
                                    // any trailing escape sequence bytes if present.
                                    let mut extra = [0u8; 8];
                                    let more = unsafe { libc::poll(&mut pfd, 1, 15) };
                                    if more > 0 && (pfd.revents & libc::POLLIN) != 0 {
                                        let _ = unsafe {
                                            libc::read(
                                                libc::STDIN_FILENO,
                                                extra.as_mut_ptr().cast(),
                                                extra.len(),
                                            )
                                        };
                                    } else {
                                        cancel_bg.cancel("escape");
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            });
            return Self {
                stop,
                handle: Some(handle),
            };
        }
        #[cfg(not(unix))]
        let _ = (is_tty, cancel, approval_paused, has_approval_gate);
        Self { stop, handle: None }
    }
}

impl Drop for TurnEscCancelGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorEvent {
    Submit(String),
    Eof,
    DoubleCtrlC,
}

struct TuiInputEditor {
    history: Vec<String>,
    idle_ctrl_c_armed: bool,
    workspace: PathBuf,
    color: bool,
}

impl TuiInputEditor {
    fn new(workspace: PathBuf, color: bool) -> Self {
        Self {
            history: Vec::new(),
            idle_ctrl_c_armed: false,
            workspace,
            color,
        }
    }

    fn record_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_owned());
        }
    }

    #[cfg(unix)]
    fn read_tty_input(&mut self, status_line: &str) -> io::Result<EditorEvent> {
        let _raw = RawModeGuard::enter(false, true)?;
        let pal = AnsiPalette::new(self.color);
        let mut buf = String::new();
        let mut cursor = 0usize;
        let mut hist_pos: Option<usize> = None;
        let mut saved_draft = String::new();
        let mut completion_hint = String::new();
        let mut in_paste = false;
        let mut workspace_files_cache: Option<Vec<String>> = None;

        let render =
            |buf: &str, cursor: usize, hint: &str, status_line: &str, prev_lines: &mut usize| {
                let mut err = io::stderr();
                if *prev_lines > 0 {
                    let _ = write!(err, "\x1b[{}A", *prev_lines);
                }
                let _ = write!(err, "\r\x1b[J");
                let mut lines_drawn = 0usize;
                if !status_line.is_empty() {
                    let _ = write!(err, "{status_line}\r\n");
                    lines_drawn += 1;
                }
                let prompt_prefix = format!("{}{}>{} ", pal.bold, pal.cyan, pal.reset);
                let cont_prefix = format!("{}…{} ", pal.gray, pal.reset);
                let display_lines: Vec<&str> = buf.split('\n').collect();
                for (idx, line) in display_lines.iter().enumerate() {
                    if idx == 0 {
                        let _ = write!(err, "{prompt_prefix}{line}");
                    } else {
                        let _ = write!(err, "\r\n{cont_prefix}{line}");
                        lines_drawn += 1;
                    }
                }
                if !hint.is_empty() {
                    for hline in hint.lines() {
                        let _ = write!(err, "\r\n{}{hline}{}", pal.gray, pal.reset);
                        lines_drawn += 1;
                    }
                }
                // Move cursor back to the editing line/column if hint or trailing lines exist
                let before_cursor = &buf[..cursor.min(buf.len())];
                let cursor_line = before_cursor.matches('\n').count();
                let cursor_col = before_cursor
                    .rsplit('\n')
                    .next()
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                let hint_lines = if hint.is_empty() {
                    0
                } else {
                    hint.lines().count()
                };
                let total_edit_lines = display_lines.len().saturating_sub(1);
                let move_up = (total_edit_lines - cursor_line) + hint_lines;
                if move_up > 0 {
                    let _ = write!(err, "\x1b[{move_up}A");
                }
                let col_offset = 2 + cursor_col;
                let _ = write!(err, "\r");
                if col_offset > 0 {
                    let _ = write!(err, "\x1b[{col_offset}C");
                }
                let _ = err.flush();
                *prev_lines = lines_drawn.saturating_sub(move_up);
            };

        let mut prev_lines = 0usize;
        {
            let mut err = io::stderr();
            let _ = write!(err, "\r\n");
            let _ = err.flush();
        }
        render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);

        let mut stdin = io::stdin();
        let mut byte_buf = [0u8; 1];
        loop {
            if stdin.read(&mut byte_buf)? == 0 {
                let mut err = io::stderr();
                let _ = write!(err, "\r\n");
                let _ = err.flush();
                return Ok(EditorEvent::Eof);
            }
            let b = byte_buf[0];

            // Handle Ctrl-C
            if b == 0x03 {
                if !buf.is_empty() {
                    buf.clear();
                    cursor = 0;
                    completion_hint.clear();
                    self.idle_ctrl_c_armed = false;
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                    continue;
                }
                if self.idle_ctrl_c_armed {
                    let mut err = io::stderr();
                    let _ = write!(err, "\r\n");
                    let _ = err.flush();
                    return Ok(EditorEvent::DoubleCtrlC);
                }
                self.idle_ctrl_c_armed = true;
                completion_hint = "Press Ctrl-C again (or /exit) to quit.".to_owned();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }
            self.idle_ctrl_c_armed = false;

            // Ctrl-D on empty buffer exits cleanly
            if b == 0x04 && buf.is_empty() {
                let mut err = io::stderr();
                let _ = write!(err, "\r\n");
                let _ = err.flush();
                return Ok(EditorEvent::Eof);
            }

            // Ctrl-J inserts newline (multiline editing)
            if b == 0x0a {
                buf.insert(cursor, '\n');
                cursor += 1;
                completion_hint.clear();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }

            // Enter (\r): submit unless inside bracketed paste or backslash continuation
            if b == 0x0d {
                if in_paste {
                    buf.insert(cursor, '\n');
                    cursor += 1;
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                    continue;
                }
                if buf.ends_with('\\') && cursor == buf.len() {
                    buf.pop();
                    cursor = cursor.saturating_sub(1);
                    buf.insert(cursor, '\n');
                    cursor += 1;
                    completion_hint.clear();
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                    continue;
                }
                completion_hint.clear();
                render(&buf, buf.len(), "", status_line, &mut prev_lines);
                let mut err = io::stderr();
                let _ = write!(err, "\r\n");
                let _ = err.flush();
                return Ok(EditorEvent::Submit(buf));
            }

            // Backspace (0x7f / 0x08)
            if b == 0x7f || b == 0x08 {
                if cursor > 0 {
                    let prev_char_start = buf[..cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    buf.drain(prev_char_start..cursor);
                    cursor = prev_char_start;
                }
                completion_hint.clear();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }

            // Ctrl-A (Home), Ctrl-E (End), Ctrl-U (clear line), Ctrl-K (kill to end), Ctrl-W (kill word)
            if b == 0x01 {
                cursor = buf[..cursor].rfind('\n').map_or(0, |p| p + 1);
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }
            if b == 0x05 {
                cursor = buf[cursor..]
                    .find('\n')
                    .map_or(buf.len(), |rel| cursor + rel);
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }
            if b == 0x15 {
                let line_start = buf[..cursor].rfind('\n').map_or(0, |p| p + 1);
                buf.drain(line_start..cursor);
                cursor = line_start;
                completion_hint.clear();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }
            if b == 0x0b {
                let line_end = buf[cursor..]
                    .find('\n')
                    .map_or(buf.len(), |rel| cursor + rel);
                buf.drain(cursor..line_end);
                completion_hint.clear();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }
            if b == 0x17 {
                if cursor > 0 {
                    let mut start = cursor;
                    while start > 0 && buf.as_bytes()[start - 1].is_ascii_whitespace() {
                        start -= 1;
                    }
                    while start > 0 && !buf.as_bytes()[start - 1].is_ascii_whitespace() {
                        start -= 1;
                    }
                    buf.drain(start..cursor);
                    cursor = start;
                }
                completion_hint.clear();
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }

            // Tab completion (`/` slash commands & `@path` fuzzy workspace files)
            if b == b'\t' {
                let before = &buf[..cursor];
                if before.starts_with('/') && !before.contains(char::is_whitespace) {
                    let matches = complete_slash_commands(before);
                    if matches.len() == 1 {
                        let completed = format!("{} ", matches[0].name);
                        buf.replace_range(..cursor, &completed);
                        cursor = completed.len();
                        completion_hint.clear();
                    } else if !matches.is_empty() {
                        completion_hint = matches
                            .iter()
                            .map(|m| {
                                if m.args.is_empty() {
                                    format!("  {}  — {}", m.name, m.description)
                                } else {
                                    format!("  {} {}  — {}", m.name, m.args, m.description)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                    }
                } else if let Some(at_pos) = before.rfind('@') {
                    let valid_boundary =
                        at_pos == 0 || before.as_bytes()[at_pos - 1].is_ascii_whitespace();
                    let query = &before[at_pos + 1..];
                    if valid_boundary && !query.contains(char::is_whitespace) {
                        let files = workspace_files_cache
                            .get_or_insert_with(|| collect_workspace_files(&self.workspace));
                        let matches = fuzzy_match_workspace_paths(query, files);
                        if matches.len() == 1 {
                            let replacement = format!("@{} ", matches[0]);
                            buf.replace_range(at_pos..cursor, &replacement);
                            cursor = at_pos + replacement.len();
                            completion_hint.clear();
                        } else if !matches.is_empty() {
                            let replacement = format!("@{}", matches[0]);
                            buf.replace_range(at_pos..cursor, &replacement);
                            cursor = at_pos + replacement.len();
                            completion_hint = matches
                                .iter()
                                .take(8)
                                .map(|p| format!("  @{p}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                        }
                    }
                }
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                continue;
            }

            // Escape sequences (Arrows, Alt+Enter, Shift+Enter CSI-u, Bracketed Paste, Delete)
            if b == 0x1b {
                let mut pfd = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
                if ready <= 0 {
                    completion_hint.clear();
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                    continue;
                }
                let mut next = [0u8; 1];
                if stdin.read(&mut next)? == 0 {
                    continue;
                }
                if next[0] == b'\r' || next[0] == b'\n' {
                    // Alt+Enter -> newline
                    buf.insert(cursor, '\n');
                    cursor += 1;
                    completion_hint.clear();
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                    continue;
                }
                if next[0] == b'[' {
                    let mut seq = Vec::new();
                    for _ in 0..12 {
                        let mut ch = [0u8; 1];
                        if stdin.read(&mut ch)? == 0 {
                            break;
                        }
                        seq.push(ch[0]);
                        if ch[0].is_ascii_alphabetic() || ch[0] == b'~' {
                            break;
                        }
                    }
                    match seq.as_slice() {
                        b"200~" => {
                            in_paste = true;
                        }
                        b"201~" => {
                            in_paste = false;
                        }
                        b"13;2u" | b"13;5u" => {
                            // Shift+Enter / Ctrl+Enter -> newline
                            buf.insert(cursor, '\n');
                            cursor += 1;
                        }
                        b"A" => {
                            // Up arrow: history navigation
                            if !self.history.is_empty() {
                                match hist_pos {
                                    None => {
                                        saved_draft = buf.clone();
                                        let idx = self.history.len() - 1;
                                        hist_pos = Some(idx);
                                        buf = self.history[idx].clone();
                                        cursor = buf.len();
                                    }
                                    Some(idx) if idx > 0 => {
                                        let next_idx = idx - 1;
                                        hist_pos = Some(next_idx);
                                        buf = self.history[next_idx].clone();
                                        cursor = buf.len();
                                    }
                                    _ => {}
                                }
                            }
                        }
                        b"B" => {
                            // Down arrow: history navigation
                            if let Some(idx) = hist_pos {
                                if idx + 1 < self.history.len() {
                                    let next_idx = idx + 1;
                                    hist_pos = Some(next_idx);
                                    buf = self.history[next_idx].clone();
                                    cursor = buf.len();
                                } else {
                                    hist_pos = None;
                                    buf = saved_draft.clone();
                                    cursor = buf.len();
                                }
                            }
                        }
                        b"C" => {
                            // Right arrow
                            if cursor < buf.len() {
                                if let Some(ch) = buf[cursor..].chars().next() {
                                    cursor += ch.len_utf8();
                                }
                            }
                        }
                        b"D" => {
                            // Left arrow
                            if cursor > 0 {
                                cursor = buf[..cursor]
                                    .char_indices()
                                    .next_back()
                                    .map(|(i, _)| i)
                                    .unwrap_or(0);
                            }
                        }
                        b"H" => {
                            cursor = buf[..cursor].rfind('\n').map_or(0, |p| p + 1);
                        }
                        b"F" => {
                            cursor = buf[cursor..]
                                .find('\n')
                                .map_or(buf.len(), |rel| cursor + rel);
                        }
                        b"3~" => {
                            // Delete key
                            if cursor < buf.len() {
                                if let Some(ch) = buf[cursor..].chars().next() {
                                    buf.drain(cursor..cursor + ch.len_utf8());
                                }
                            }
                        }
                        _ => {}
                    }
                    completion_hint.clear();
                    render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
                }
                continue;
            }

            // Regular UTF-8 character input
            if b >= 0x20 {
                let needed = if b < 0x80 {
                    1
                } else if (b & 0xE0) == 0xC0 {
                    2
                } else if (b & 0xF0) == 0xE0 {
                    3
                } else {
                    4
                };
                let mut utf8 = vec![b];
                for _ in 1..needed {
                    let mut cont = [0u8; 1];
                    if stdin.read(&mut cont)? == 1 {
                        utf8.push(cont[0]);
                    }
                }
                if let Ok(s) = std::str::from_utf8(&utf8) {
                    buf.insert_str(cursor, s);
                    cursor += s.len();
                }
                // Live `/` command hint while typing a slash prefix
                if buf.starts_with('/') && !buf.contains(char::is_whitespace) {
                    let matches = complete_slash_commands(&buf);
                    completion_hint = matches
                        .iter()
                        .take(6)
                        .map(|m| {
                            if m.args.is_empty() {
                                format!("  {}  — {}", m.name, m.description)
                            } else {
                                format!("  {} {}  — {}", m.name, m.args, m.description)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                } else {
                    completion_hint.clear();
                }
                render(&buf, cursor, &completion_hint, status_line, &mut prev_lines);
            }
        }
    }

    fn read_next<R: BufRead>(
        &mut self,
        is_tty: bool,
        reader: &mut R,
        status_line: &str,
    ) -> io::Result<EditorEvent> {
        #[cfg(unix)]
        if is_tty {
            return self.read_tty_input(status_line);
        }
        let _ = (is_tty, status_line);
        let mut line = String::new();
        {
            let mut err = io::stderr();
            let _ = write!(err, "\n> ");
            let _ = err.flush();
        }
        let n = read_line_bounded(reader, &mut line, MAX_FRAME_BODY_BYTES)?;
        if n == 0 {
            return Ok(EditorEvent::Eof);
        }
        Ok(EditorEvent::Submit(line))
    }
}

// ── Shared Time-Machine Helpers (`/diff`, `/rewind`, `/tree`) ────────────────

/// Compute net workspace diff against a session node ID, checkpoint ID, or
/// active leaf checkpoint.
pub fn execute_diff_command(
    workspace: &Path,
    session: Option<&JsonlTreeSession>,
    service: &ShadowGitCheckpointService,
    from_arg: Option<&str>,
    to_arg: Option<&str>,
    color: bool,
) -> Result<String, String> {
    let resolve_sel = |raw: &str| -> Result<String, String> {
        if let Some(sess) = session {
            if sess.entry(raw).is_some() {
                return sess
                    .checkpoint_for_node(raw)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("node {raw:?} has no workspace checkpoint yet"));
            }
        }
        Ok(raw.to_owned())
    };

    let (from_cp, to_cp) = match (from_arg, to_arg) {
        (Some(f), Some(t)) => (resolve_sel(f)?, Some(resolve_sel(t)?)),
        (Some(f), None) => (resolve_sel(f)?, None),
        (None, _) => {
            let active_cp = session
                .and_then(JsonlTreeSession::active_leaf_checkpoint)
                .map(str::to_owned);
            match active_cp {
                Some(leaf_cp) => {
                    // If the live workspace matches the active leaf checkpoint,
                    // show the latest turn's net diff against the previous
                    // distinct checkpoint on the branch (if one exists).
                    let matches_live = service
                        .workspace_matches_checkpoint(workspace, &leaf_cp)
                        .unwrap_or(false);
                    if matches_live {
                        if let Some(prev_cp) = session
                            .and_then(|s| s.previous_distinct_checkpoint(&leaf_cp))
                            .map(str::to_owned)
                        {
                            (prev_cp, None)
                        } else {
                            (leaf_cp, None)
                        }
                    } else {
                        (leaf_cp, None)
                    }
                }
                None => ("latest".to_owned(), None),
            }
        }
    };

    let diff = service.diff_checkpoint(workspace, &from_cp, to_cp.as_deref(), &[])?;
    if !diff.has_changes {
        return Ok(format!(
            "# workspace diff ({} -> {})\n(no differences)",
            diff.from_id, diff.to_label
        ));
    }
    let raw = format!(
        "# workspace diff ({} -> {})\n{}\n\n{}",
        diff.from_id, diff.to_label, diff.stat, diff.unified_patch
    );
    Ok(render_colored_unified_diff(&raw, color))
}

/// Atomically rewind workspace files to `node_id`'s shadow-git checkpoint AND
/// switch `session`'s active branch leaf to `node_id`.
pub fn execute_rewind_command(
    workspace: &Path,
    session: &mut JsonlTreeSession,
    service: &ShadowGitCheckpointService,
    node_id: &str,
) -> Result<(WorkspaceRewindResult, Vec<Message>), String> {
    if session.entry(node_id).is_none() {
        return Err(format!("unknown session node {node_id:?}"));
    }
    let cp_id = session
        .checkpoint_for_node(node_id)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("node {node_id:?} has no workspace checkpoint recorded in this branch")
        })?;
    let rewound = service.rewind_checkpoint(workspace, &cp_id, &[], false)?;
    if !session.checkout_node(node_id) {
        return Err(format!("failed checking out session node {node_id:?}"));
    }
    let messages = session.active_branch_messages();
    Ok((rewound, messages))
}

// ── Env / Usage / JSON Schema / Ambient Provider Helpers ─────────────────────

/// Fixed conformance retry budget for `--output-schema` and `--verify-cmd`
/// (`ResourceClass::Fixed`).
const CONFORMANCE_RETRY_BUDGET: usize = 2;

const PLAN_MODE_MUTATING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
];

const PLAN_MODE_SYSTEM_NOTE: &str = "\
[Plan Mode Active: Workspace-mutating tools are disabled. Inspect files, search code, and produce a concise, actionable implementation plan without modifying workspace files.]";

/// Resolve API key for standalone CLI / ACP sessions based on explicit
/// `--api-key-env`, inferred wire protocol, and provider URL.
pub fn resolve_default_api_key(
    api_key_env: Option<&str>,
    protocol: crate::wire::Protocol,
    provider_url: &str,
) -> String {
    if let Some(var) = api_key_env {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    let url_l = provider_url.to_ascii_lowercase();
    if url_l.contains("openrouter.ai") {
        if let Ok(val) = std::env::var("OPENROUTER_API_KEY") {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    if url_l.contains("deepseek.com") {
        if let Ok(val) = std::env::var("DEEPSEEK_API_KEY") {
            if !val.trim().is_empty() {
                return val;
            }
        }
    }
    if url_l.starts_with("http://127.0.0.1") || url_l.starts_with("http://localhost") {
        if let Ok(val) = std::env::var("TOFU_API_KEY") {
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
        _ => &[
            "OPENAI_API_KEY",
            "TOFU_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "DEEPSEEK_API_KEY",
        ],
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

/// Fast loopback probe for a live local `tofu-server` (default port 15000) or
/// local Ollama daemon (port 11434), returning `(base_url, optional_first_model)`.
fn probe_local_loopback_server(port: u16) -> Option<(String, Option<String>)> {
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).ok()?;
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let models_url = format!("{base_url}/models");
    let mut req = ureq::get(&models_url).timeout(Duration::from_millis(250));
    if let Ok(key) = std::env::var("TOFU_API_KEY") {
        if !key.trim().is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", key.trim()));
        }
    }
    let first_model = req
        .call()
        .ok()
        .and_then(|resp| {
            read_to_string_bounded(resp.into_reader(), MAX_FRAME_BODY_BYTES, "models response").ok()
        })
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.get("data")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("id").and_then(Value::as_str))
                .map(str::to_owned)
        });
    Some((base_url, first_model))
}

fn normalize_ollama_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    if with_scheme.ends_with("/v1") {
        with_scheme
    } else {
        format!("{with_scheme}/v1")
    }
}

/// Pure, unit-testable ambient provider URL & default model resolver checking:
/// 1. Explicit URL/model env vars (`TOFU_*`, `OPENAI_*`, `ANTHROPIC_*`,
///    `GEMINI_*`, `OPENROUTER_*`, `DEEPSEEK_*`, `OLLAMA_HOST`, `TOFU_API_URL`),
/// 2. Ambient provider API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
///    `GEMINI_API_KEY`/`GOOGLE_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY`),
/// 3. Local running `tofu-server` (loopback `TOFU_PORT` / `15000`),
/// 4. Local running Ollama (`11434`),
/// 5. Fallback (`https://api.openai.com/v1`, `gpt-4o`).
fn resolve_ambient_provider_and_model_with<E, P>(env_var: E, probe_local: P) -> (String, String)
where
    E: Fn(&str) -> Option<String>,
    P: Fn(u16) -> Option<(String, Option<String>)>,
{
    let non_empty = |k: &str| -> Option<String> {
        env_var(k)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let explicit_model = non_empty("TOFU_MODEL")
        .or_else(|| non_empty("OPENAI_MODEL"))
        .or_else(|| non_empty("ANTHROPIC_MODEL"))
        .or_else(|| non_empty("GEMINI_MODEL"))
        .or_else(|| non_empty("OPENROUTER_MODEL"))
        .or_else(|| non_empty("DEEPSEEK_MODEL"))
        .or_else(|| non_empty("OLLAMA_MODEL"));

    // 1. Explicit provider base URL overrides.
    if let Some(url) = non_empty("TOFU_PROVIDER_URL")
        .or_else(|| non_empty("OPENAI_BASE_URL"))
        .or_else(|| non_empty("OPENAI_API_BASE"))
    {
        return (url, explicit_model.unwrap_or_else(|| "gpt-4o".to_owned()));
    }
    if let Some(url) = non_empty("ANTHROPIC_BASE_URL") {
        return (
            url,
            explicit_model.unwrap_or_else(|| "claude-sonnet-4-6".to_owned()),
        );
    }
    if let Some(url) = non_empty("GEMINI_BASE_URL") {
        return (
            url,
            explicit_model.unwrap_or_else(|| "gemini-3.8-flash".to_owned()),
        );
    }
    if let Some(url) = non_empty("OPENROUTER_BASE_URL") {
        return (
            url,
            explicit_model.unwrap_or_else(|| "anthropic/claude-sonnet-4-6".to_owned()),
        );
    }
    if let Some(url) = non_empty("DEEPSEEK_BASE_URL") {
        return (
            url,
            explicit_model.unwrap_or_else(|| "deepseek-chat".to_owned()),
        );
    }
    if let Some(host) = non_empty("OLLAMA_HOST") {
        return (
            normalize_ollama_base_url(&host),
            explicit_model.unwrap_or_else(|| "qwen2.5-coder".to_owned()),
        );
    }
    if let Some(api_url) = non_empty("TOFU_API_URL") {
        let base = api_url.trim_end_matches('/');
        let v1 = if base.ends_with("/v1") {
            base.to_owned()
        } else {
            format!("{base}/v1")
        };
        return (v1, explicit_model.unwrap_or_else(|| "gpt-4o".to_owned()));
    }

    // 2. Ambient cloud provider API keys (zero-friction out-of-the-box detection).
    if non_empty("OPENAI_API_KEY").is_some() {
        return (
            "https://api.openai.com/v1".to_owned(),
            explicit_model.unwrap_or_else(|| "gpt-4o".to_owned()),
        );
    }
    if non_empty("ANTHROPIC_API_KEY").is_some() {
        return (
            "https://api.anthropic.com/v1".to_owned(),
            explicit_model.unwrap_or_else(|| "claude-sonnet-4-6".to_owned()),
        );
    }
    if non_empty("GEMINI_API_KEY").is_some() || non_empty("GOOGLE_API_KEY").is_some() {
        return (
            "https://generativelanguage.googleapis.com/v1beta".to_owned(),
            explicit_model.unwrap_or_else(|| "gemini-3.8-flash".to_owned()),
        );
    }
    if non_empty("OPENROUTER_API_KEY").is_some() {
        return (
            "https://openrouter.ai/api/v1".to_owned(),
            explicit_model.unwrap_or_else(|| "anthropic/claude-sonnet-4-6".to_owned()),
        );
    }
    if non_empty("DEEPSEEK_API_KEY").is_some() {
        return (
            "https://api.deepseek.com/v1".to_owned(),
            explicit_model.unwrap_or_else(|| "deepseek-chat".to_owned()),
        );
    }

    // 3. Local running `tofu-server` loopback auto-detection.
    let tofu_port = non_empty("TOFU_PORT")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(15000);
    if let Some((url, probed_model)) = probe_local(tofu_port) {
        return (
            url,
            explicit_model
                .or(probed_model)
                .unwrap_or_else(|| "gpt-4o".to_owned()),
        );
    }

    // 4. Local running Ollama loopback auto-detection.
    if let Some((url, probed_model)) = probe_local(11434) {
        return (
            url,
            explicit_model
                .or(probed_model)
                .unwrap_or_else(|| "qwen2.5-coder".to_owned()),
        );
    }

    // 5. Fallback defaults.
    (
        "https://api.openai.com/v1".to_owned(),
        explicit_model.unwrap_or_else(|| "gpt-4o".to_owned()),
    )
}

/// Resolve the default provider base URL using ambient env keys and local server detection.
pub fn resolve_default_provider_url() -> String {
    resolve_ambient_provider_and_model_with(|k| std::env::var(k).ok(), probe_local_loopback_server)
        .0
}

/// Resolve the default model identifier using ambient env keys and local server detection.
pub fn resolve_default_model() -> String {
    resolve_ambient_provider_and_model_with(|k| std::env::var(k).ok(), probe_local_loopback_server)
        .1
}

/// Extract a JSON value from model output (accepting raw JSON or a fenced
/// ` ```json ... ``` ` block).
pub fn extract_json_value_from_output(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("model output is empty (expected JSON)".to_owned());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }
    // Extract first fenced code block (` ```json ` or ` ``` `).
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body_start = after.find('\n').map_or(0, |i| i + 1);
        let rest = &after[body_start..];
        if let Some(end) = rest.find("```") {
            let block = rest[..end].trim();
            if let Ok(val) = serde_json::from_str::<Value>(block) {
                return Ok(val);
            }
        }
    }
    // Try scanning the first balanced `{ ... }` or `[ ... ]` respecting string literals.
    for (open, close) in [(b'{', b'}'), (b'[', b']')] {
        if let Some(candidate) =
            crate::engine::json_extract::extract_first_balanced_json(trimmed, open, close)
        {
            if let Ok(val) = serde_json::from_str::<Value>(candidate) {
                return Ok(val);
            }
        }
    }
    Err("model output is not valid JSON".to_owned())
}

/// Pure-Rust JSON Schema validator for `--output-schema <FILE>` supporting
/// `type`, `nullable`, `enum`, `const`, `required`, `properties`,
/// `additionalProperties`, `items`, `minItems`, `maxItems`, `minLength`,
/// `maxLength`, `pattern`, numeric bounds, `allOf`, `anyOf`, `oneOf`, `not`,
/// and local JSON Pointer `$ref` (`#/$defs/...`, `#/definitions/...`).
pub fn validate_json_against_schema(instance: &Value, schema: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    validate_schema_node(instance, schema, schema, "$", &mut errors, 0);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn resolve_local_ref<'a>(root: &'a Value, ref_str: &str) -> Option<&'a Value> {
    let pointer = ref_str.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    root.pointer(pointer)
}

fn matches_json_type(instance: &Value, type_name: &str) -> bool {
    match type_name {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "integer" => {
            instance.is_i64()
                || instance.is_u64()
                || instance
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        "number" => instance.is_number(),
        "string" => instance.is_string(),
        "array" => instance.is_array(),
        "object" => instance.is_object(),
        _ => true,
    }
}

fn validate_schema_node(
    instance: &Value,
    schema: &Value,
    root: &Value,
    path: &str,
    errors: &mut Vec<String>,
    depth: usize,
) {
    if depth > 64 {
        errors.push(format!("{path}: schema recursion limit exceeded"));
        return;
    }
    if let Some(b) = schema.as_bool() {
        if !b {
            errors.push(format!("{path}: schema disallows any value"));
        }
        return;
    }
    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if let Some(target) = resolve_local_ref(root, ref_str) {
            validate_schema_node(instance, target, root, path, errors, depth + 1);
        } else {
            errors.push(format!("{path}: unresolved schema $ref {ref_str:?}"));
        }
    }

    if let Some(expected_const) = obj.get("const") {
        if instance != expected_const {
            errors.push(format!(
                "{path}: expected constant {expected_const}, got {instance}"
            ));
        }
    }

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        if !enum_vals.iter().any(|v| v == instance) {
            errors.push(format!(
                "{path}: value {instance} is not in allowed enum {enum_vals:?}"
            ));
        }
    }

    let nullable = obj
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(type_val) = obj.get("type") {
        let ok = if nullable && instance.is_null() {
            true
        } else {
            match type_val {
                Value::String(t) => matches_json_type(instance, t),
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|t| matches_json_type(instance, t)),
                _ => true,
            }
        };
        if !ok {
            errors.push(format!("{path}: expected type {type_val}, got {instance}"));
        }
    }

    if let Some(s) = instance.as_str() {
        let len = s.chars().count();
        if let Some(min_l) = obj.get("minLength").and_then(Value::as_u64) {
            if (len as u64) < min_l {
                errors.push(format!("{path}: string length {len} < minLength {min_l}"));
            }
        }
        if let Some(max_l) = obj.get("maxLength").and_then(Value::as_u64) {
            if (len as u64) > max_l {
                errors.push(format!("{path}: string length {len} > maxLength {max_l}"));
            }
        }
        if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
            if let Ok(re) = regex::Regex::new(pat) {
                if !re.is_match(s) {
                    errors.push(format!("{path}: string does not match pattern {pat:?}"));
                }
            }
        }
    }

    if let Some(n) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
            if n < min {
                errors.push(format!("{path}: number {n} < minimum {min}"));
            }
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
            if n > max {
                errors.push(format!("{path}: number {n} > maximum {max}"));
            }
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
            if n <= ex_min {
                errors.push(format!("{path}: number {n} <= exclusiveMinimum {ex_min}"));
            }
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
            if n >= ex_max {
                errors.push(format!("{path}: number {n} >= exclusiveMaximum {ex_max}"));
            }
        }
    }

    if let Some(arr) = instance.as_array() {
        if let Some(min_i) = obj.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min_i {
                errors.push(format!(
                    "{path}: array len {} < minItems {min_i}",
                    arr.len()
                ));
            }
        }
        if let Some(max_i) = obj.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_i {
                errors.push(format!(
                    "{path}: array len {} > maxItems {max_i}",
                    arr.len()
                ));
            }
        }
        if let Some(items_schema) = obj.get("items") {
            for (idx, elem) in arr.iter().enumerate() {
                let child_path = format!("{path}[{idx}]");
                validate_schema_node(elem, items_schema, root, &child_path, errors, depth + 1);
            }
        }
    }

    if let Some(map) = instance.as_object() {
        if let Some(min_p) = obj.get("minProperties").and_then(Value::as_u64) {
            if (map.len() as u64) < min_p {
                errors.push(format!(
                    "{path}: object properties {} < minProperties {min_p}",
                    map.len()
                ));
            }
        }
        if let Some(max_p) = obj.get("maxProperties").and_then(Value::as_u64) {
            if (map.len() as u64) > max_p {
                errors.push(format!(
                    "{path}: object properties {} > maxProperties {max_p}",
                    map.len()
                ));
            }
        }
        if let Some(req) = obj.get("required").and_then(Value::as_array) {
            for key in req.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    errors.push(format!("{path}: missing required property {key:?}"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(props_map) = props {
            for (k, prop_schema) in props_map {
                if let Some(v) = map.get(k) {
                    let child_path = format!("{path}.{k}");
                    validate_schema_node(v, prop_schema, root, &child_path, errors, depth + 1);
                }
            }
        }
        if let Some(addl) = obj.get("additionalProperties") {
            for (k, v) in map {
                if props.is_some_and(|p| p.contains_key(k)) {
                    continue;
                }
                let child_path = format!("{path}.{k}");
                match addl {
                    Value::Bool(false) => {
                        errors.push(format!(
                            "{child_path}: additional property {k:?} not allowed"
                        ));
                    }
                    Value::Bool(true) => {}
                    subschema => {
                        validate_schema_node(v, subschema, root, &child_path, errors, depth + 1);
                    }
                }
            }
        }
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_schema_node(instance, sub, root, path, errors, depth + 1);
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let matched = any_of.iter().any(|sub| {
            let mut sub_errs = Vec::new();
            validate_schema_node(instance, sub, root, path, &mut sub_errs, depth + 1);
            sub_errs.is_empty()
        });
        if !matched {
            errors.push(format!("{path}: value does not satisfy anyOf subschemas"));
        }
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let count = one_of
            .iter()
            .filter(|sub| {
                let mut sub_errs = Vec::new();
                validate_schema_node(instance, sub, root, path, &mut sub_errs, depth + 1);
                sub_errs.is_empty()
            })
            .count();
        if count != 1 {
            errors.push(format!(
                "{path}: expected value to satisfy exactly 1 oneOf subschema, matched {count}"
            ));
        }
    }
    if let Some(not_schema) = obj.get("not") {
        let mut sub_errs = Vec::new();
        validate_schema_node(instance, not_schema, root, path, &mut sub_errs, depth + 1);
        if sub_errs.is_empty() {
            errors.push(format!(
                "{path}: value unexpectedly matched `not` subschema"
            ));
        }
    }
}

fn read_pipe_bounded_and_drain<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0_u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    let take = count.min(remaining);
                    out.extend_from_slice(&buf[..take]);
                    if count > take {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

type BoundedPipeReader = (thread::JoinHandle<()>, mpsc::Receiver<(Vec<u8>, bool)>);

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    reader: R,
    max_bytes: usize,
) -> BoundedPipeReader {
    let (tx, rx) = mpsc::sync_channel(1);
    let handle = thread::spawn(move || {
        let _ = tx.send(read_pipe_bounded_and_drain(reader, max_bytes));
    });
    (handle, rx)
}

fn join_bounded_pipe_reader(
    reader: BoundedPipeReader,
    deadline: Instant,
    context: &str,
    label: &str,
) -> (Vec<u8>, bool) {
    let (handle, rx) = reader;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let received = if remaining.is_zero() {
        rx.try_recv().map_err(|err| match err {
            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
            mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
        })
    } else {
        rx.recv_timeout(remaining)
    };
    match received {
        Ok(value) => {
            let _ = handle.join();
            value
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            (Vec::new(), true)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            eprintln!(
                "tofu-core-rs {context}: detached blocked {label} reader after reap grace elapsed"
            );
            drop(handle);
            (Vec::new(), true)
        }
    }
}

/// Run a subprocess without an artificial wall-clock timeout (because
/// `tofu_paper::build_runner::toolchain::run_command_bounded_with_grace`
/// computes `Instant::now() + timeout`, which panics on `Duration::MAX`),
/// while still forcing `Stdio::null()`, isolating the Unix process group,
/// observing `cancel`, and concurrently draining stdout/stderr up to
/// `max_stream_bytes` with `REAP_GRACE_MS` reader-join grace.
fn run_bounded_streams_without_timeout(
    command: &mut Command,
    max_stream_bytes: usize,
    reap_grace: Duration,
    cancel: &CancelToken,
    context: &str,
) -> io::Result<BoundedOutput> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("{context} cancelled"),
        ));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut guard = ProcessGroupReaperGuard::for_child(command.spawn()?);
    let stdout_task = guard
        .child_mut()
        .and_then(|child| child.stdout.take())
        .map(|pipe| spawn_bounded_pipe_reader(pipe, max_stream_bytes));
    let stderr_task = guard
        .child_mut()
        .and_then(|child| child.stderr.take())
        .map(|pipe| spawn_bounded_pipe_reader(pipe, max_stream_bytes));

    let status = loop {
        let polled = match guard.child_mut() {
            Some(child) => child.try_wait(),
            None => break Err(io::Error::other(format!("{context} lost child handle"))),
        };
        match polled {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if cancel.is_cancelled() {
                    let _ = guard.reap_now();
                    break Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        format!("{context} cancelled"),
                    ));
                }
                thread::sleep(Duration::from_millis(COMMAND_POLL_MS));
            }
            Err(err) => {
                let _ = guard.reap_now();
                break Err(err);
            }
        }
    };
    let _ = guard.reap_now();

    let drain_deadline = Instant::now() + reap_grace;
    match status {
        Ok(status) => {
            let (stdout, stdout_truncated) = stdout_task
                .map(|task| join_bounded_pipe_reader(task, drain_deadline, context, "stdout"))
                .unwrap_or((Vec::new(), false));
            let (stderr, stderr_truncated) = stderr_task
                .map(|task| join_bounded_pipe_reader(task, drain_deadline, context, "stderr"))
                .unwrap_or((Vec::new(), false));
            Ok(BoundedOutput {
                status,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            })
        }
        Err(err) => {
            if let Some(task) = stdout_task {
                let _ = join_bounded_pipe_reader(task, drain_deadline, context, "stdout");
            }
            if let Some(task) = stderr_task {
                let _ = join_bounded_pipe_reader(task, drain_deadline, context, "stderr");
            }
            Err(err)
        }
    }
}

fn run_verify_shell_command_bounded(
    workspace: &Path,
    cmd: &str,
    timeout: Option<Duration>,
    max_stream_bytes: usize,
    cancel: &CancelToken,
) -> Result<(i32, String, String), String> {
    if cancel.is_cancelled() {
        return Err(format!("--verify-cmd `{cmd}` cancelled"));
    }
    let mut command = {
        #[cfg(unix)]
        {
            let mut c = Command::new("sh");
            c.arg("-c").arg(cmd);
            c
        }
        #[cfg(not(unix))]
        {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(cmd);
            c
        }
    };
    if workspace.is_dir() {
        command.current_dir(workspace);
    }
    command.stdin(Stdio::null());
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let bounded_timeout = timeout.filter(|d| {
        Instant::now()
            .checked_add(*d)
            .and_then(|deadline| deadline.checked_add(reap_grace))
            .is_some()
    });
    let result = match bounded_timeout {
        Some(limit) => run_bounded_subprocess(
            &mut command,
            limit,
            max_stream_bytes,
            "headless_cli_verify_cmd",
        ),
        None => run_bounded_streams_without_timeout(
            &mut command,
            max_stream_bytes,
            reap_grace,
            cancel,
            "headless_cli_verify_cmd",
        ),
    };
    let output = result.map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut => format!("--verify-cmd `{cmd}` timed out: {e}"),
        io::ErrorKind::Interrupted if cancel.is_cancelled() => {
            format!("--verify-cmd `{cmd}` cancelled")
        }
        _ => format!("failed spawning --verify-cmd `{cmd}`: {e}"),
    })?;
    let code = output.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((code, stdout, stderr))
}

/// Execute `--verify-cmd <CMD>` with `Stdio::null()` and bounded concurrent
/// stdout/stderr draining (`subprocess_output_max_bytes()`). Uses the exact
/// caller-supplied `--command-timeout` when provided; otherwise runs without an
/// arbitrary timeout (matching `CommandVerificationHook`) so long build/test
/// suites complete cleanly, while still observing `cancel`.
fn run_verify_shell_command(
    workspace: &Path,
    cmd: &str,
    timeout: Option<Duration>,
    cancel: &CancelToken,
) -> Result<(i32, String, String), String> {
    run_verify_shell_command_bounded(
        workspace,
        cmd,
        timeout,
        subprocess_output_max_bytes(),
        cancel,
    )
}

fn fork_session_to_new_file(
    source: &JsonlTreeSession,
    workspace: &Path,
    model: &str,
    profile: &str,
    target_node: Option<&str>,
) -> Result<JsonlTreeSession, String> {
    let mut cloned = source.clone();
    if let Some(node_id) = target_node {
        if !cloned.checkout_node(node_id) {
            return Err(format!("unknown session node {node_id:?}"));
        }
    }
    let msgs = cloned.active_branch_messages();
    let active_cp = cloned.active_leaf_checkpoint().map(str::to_owned);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let parent_dir = source
        .path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(JsonlTreeSession::default_sessions_dir);
    let fork_path = parent_dir.join(format!("{}-fork-{ts}.jsonl", source.session_id()));
    let mut forked = JsonlTreeSession::open_or_create(&fork_path, workspace, model, profile)
        .map_err(|e| {
            format!(
                "failed creating forked session {}: {e}",
                fork_path.display()
            )
        })?;
    let last_idx = msgs.len().saturating_sub(1);
    for (idx, msg) in msgs.iter().enumerate() {
        let cp = if idx == last_idx {
            active_cp.clone()
        } else {
            None
        };
        forked
            .append_message_with_checkpoint(msg, cp)
            .map_err(|e| format!("failed copying history into forked session: {e}"))?;
    }
    Ok(forked)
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
      --session <FILE.jsonl>  Append-only JSONL tree session file (resume + append + checkpoints)
      --diff [NODE]           Show real net workspace diff from NODE/checkpoint (no LLM call)
      --rewind <NODE>         Atomically rewind workspace + session tree to NODE (requires --session)
      --tree [NODE]           Show session tree or checkout NODE (--sync-workspace to restore files)
      --fork <NODE>           Fork a new branch from NODE inside --session (supports --sync-workspace)
      --sync-workspace        With --tree/--fork <NODE>, also rewind workspace files to NODE's checkpoint
      --output-schema <FILE>  Validate final JSON output against JSON Schema with automatic conformance retry
      --verify-cmd <CMD>      Run shell verification command after completion; auto-repair on non-zero exit
      --mcp-config <FILE>     Load standalone .mcp.json server definitions (repeatable)
      --hooks <FILE>          Load declarative hooks JSON (.tofu/hooks.json format)
      --no-hooks              Disable auto-discovery of ~/.tofu/hooks.json & .tofu/hooks.json
      --export-atif <FILE>    Export ATIF-v1.7 trajectory JSON atomically (flushes on SIGTERM/SIGINT)
      --system <TEXT>         Additional custom system prompt text
      --max-tokens <N>        Max output tokens per round (default: 16384)
      --temperature <F>       Sampling temperature
      --context-window <N>    Explicit context window override
      --sandbox <MODE>        OS sandbox mode: auto | workspace | none (default: auto)
      --no-sandbox            Alias for --sandbox none (trusted container/CI mode)
      --command-timeout <S>   Default per-command timeout in seconds when omitted by model
      --server <URL>          Execute remotely via a ToFu server POST /api/v4/agent/run
  -h, --help                  Show this help"
    );
}

fn print_chat_usage() {
    println!(
        "\
Usage: tofu chat [OPTIONS]

Interactive streaming terminal coding agent TUI v2 powered by AgentRunner (zero daemon, zero DB).

Options:
      --model <MODEL>         Model identifier (default: $TOFU_MODEL / $OPENAI_MODEL / gpt-4o)
      --cwd <DIR>             Workspace directory (default: current directory)
      --resume <ID|FILE>      Resume or create a named JSONL tree session
      --fork <NODE>           With --resume, fork from NODE into a new branch/session
      --profile <PROFILE>     Tool profile: minimal | coding | full (default: coding)
      --reasoning-effort <L>  Reasoning effort: off | none | minimal | low | medium | high | xhigh | max
      --provider-url <URL>    Provider base URL (default: ambient key / local tofu-server / OpenAI)
      --api-key-env <VAR>     Env var holding provider API key (default: auto-detected)
      --protocol <PROTO>      Wire protocol: openai | responses | anthropic | gemini (auto)
      --mcp-config <FILE>     Load standalone .mcp.json server definitions (repeatable)
      --hooks <FILE>          Load declarative hooks JSON (.tofu/hooks.json format)
      --no-hooks              Disable auto-discovery of ~/.tofu/hooks.json & .tofu/hooks.json
      --approve               Prompt interactively [y/N/a] before file writes and run_command
      --server <URL>          Execute multi-turn streaming SSE turns against a remote ToFu server
  -h, --help                  Show this help

Interactive commands & features:
  @path/to/file               Fuzzy Tab-complete and attach workspace file content
  Alt+Enter / Ctrl+J / \\      Insert newline for multi-line editing (Up/Down for history)
  Ctrl-C / Esc (in turn)      Cancel only the current generation/tool call and return to prompt
  Ctrl-C x2 (idle)            Exit cleanly

  /diff [NODE [TO_NODE]]      Show real net workspace diff from a session node or checkpoint
  /rewind <NODE>              Atomically restore workspace files and checkout session node
  /tree [NODE] [--sync-workspace|--no-sync] Display session tree or switch active branch
  /fork [NODE]                Fork current branch (or NODE) into an independent session file
  /plan [on|off|status]       Toggle read-only Plan Mode (disables workspace-mutating tools)
  /mcp [reload]               Show discovered .mcp.json servers/tools or reload connections
  /hooks [reload]             Show loaded .tofu/hooks.json rules or reload from disk
  /compact                    Compact older history via tofu-compaction structured summary
  /model [MODEL]              Show or switch active model
  /profile [minimal|coding|full] Show or switch tool profile
  /reasoning [LEVEL|clear]    Show, switch, or clear reasoning effort
  /cost                       Show cumulative tokens, cache hit rate, context %, and cost
  /session                    Show session ID, JSONL path, leaf node, and checkpoint
  /clear                      Start a clean branch in the session tree
  /help                       Show commands
  /exit                       Quit REPL"
    );
}

/// Split a completed Turn's non-system outcome messages into the Layer-4 meta
/// blocks inserted before the turn's opening user message and the messages that
/// follow that user message. Callers persist `meta_before -> user_msg ->
/// tail_after` so resumed JSONL history preserves the exact sent wire order
/// (`<system_turn_context>` meta precedes its user prompt, followed by the
/// assistant/tool/recovery messages).
fn split_turn_session_tail<'a>(
    non_system: &[&'a Message],
    prior_len: usize,
    user_msg: &Message,
) -> (Vec<&'a Message>, Vec<&'a Message>) {
    let old_len = prior_len.saturating_sub(1).min(non_system.len());
    let user_pos = non_system[old_len..]
        .iter()
        .position(|m| m.role == Role::User && !m.is_meta && m.content == user_msg.content)
        .map(|offset| old_len + offset);
    match user_pos {
        Some(pos) => (
            non_system[old_len..pos].to_vec(),
            non_system[pos + 1..].to_vec(),
        ),
        None => (Vec::new(), non_system[old_len..].to_vec()),
    }
}

/// Result of one multi-turn streaming remote `--server` chat turn.
#[derive(Debug, Clone)]
pub struct RemoteServerTurnResult {
    pub content: String,
    pub usage: Option<Value>,
    pub cancelled: bool,
}

fn serialize_messages_for_remote(history: &[Message]) -> Vec<Value> {
    history
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| {
            let role = match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), json!(role));
            obj.insert("content".into(), json!(m.content));
            if let Some(cid) = m.tool_call_id.as_deref() {
                obj.insert("tool_call_id".into(), json!(cid));
            }
            Value::Object(obj)
        })
        .collect()
}

fn read_remote_sse_stream<R: BufRead>(
    reader: &mut R,
    sink: &dyn EventSink,
    cancel: &CancelToken,
) -> Result<RemoteServerTurnResult, String> {
    let mut line = String::new();
    let mut content = String::new();
    let mut last_usage: Option<Value> = None;
    let mut cancelled = false;
    loop {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        line.clear();
        match read_line_bounded(reader, &mut line, MAX_FRAME_BODY_BYTES) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                return Err(format!("SSE stream read error: {err}"));
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let Some(data) = trimmed
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        let Ok(frame) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(err_msg) = frame
            .pointer("/error/message")
            .or_else(|| frame.get("error"))
            .and_then(Value::as_str)
        {
            return Err(format!("server stream error: {err_msg}"));
        }
        // 1. OpenAI-compatible SSE relay frames from `/api/v4/agent/run` (`stream_headless_task`)
        if let Some(choices) = frame.get("choices").and_then(Value::as_array) {
            if let Some(first) = choices.first() {
                if let Some(delta_txt) = first
                    .pointer("/delta/content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    content.push_str(delta_txt);
                    sink.publish(&json!({"type": "delta", "content": delta_txt}));
                }
                if let Some(think_txt) = first
                    .pointer("/delta/reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    sink.publish(&json!({"type": "delta", "thinking": think_txt}));
                }
            }
        }
        // 2. ToFu structured SSE event frames (`delta`, `tool_start`, `tool_end`, `usage`, `done`)
        if let Some(ev_type) = frame.get("type").and_then(Value::as_str) {
            match ev_type {
                "delta" | "content_delta" => {
                    if let Some(delta_txt) = frame
                        .get("content")
                        .or_else(|| frame.get("delta"))
                        .or_else(|| frame.get("text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        content.push_str(delta_txt);
                    }
                    sink.publish(&frame);
                }
                "tool_start" | "tool_end" | "tool_complete" | "tool_result" => {
                    sink.publish(&frame);
                }
                "usage" | "round_usage" => {
                    let u = frame.get("usage").cloned().unwrap_or_else(|| frame.clone());
                    last_usage = Some(u.clone());
                    sink.publish(&json!({"type": "usage", "usage": u}));
                }
                "done" => {
                    if content.is_empty() {
                        if let Some(out) = frame
                            .get("output")
                            .or_else(|| frame.get("content"))
                            .and_then(Value::as_str)
                        {
                            content.push_str(out);
                            sink.publish(&json!({"type": "delta", "content": out}));
                        }
                    }
                    if let Some(u) = frame.get("usage").filter(|v| v.is_object()) {
                        last_usage = Some(u.clone());
                        sink.publish(&json!({"type": "usage", "usage": u}));
                    }
                    break;
                }
                "error" => {
                    let detail = frame
                        .get("detail")
                        .or_else(|| frame.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("remote agent stream failed");
                    return Err(detail.to_owned());
                }
                _ => {}
            }
        }
        if let Some(u) = frame.get("usage").filter(|v| v.is_object()) {
            last_usage = Some(u.clone());
            sink.publish(&json!({"type": "usage", "usage": u}));
        }
    }
    Ok(RemoteServerTurnResult {
        content,
        usage: last_usage,
        cancelled,
    })
}

/// Execute one multi-turn turn against `POST {server_url}/api/v4/agent/run`
/// sending the FULL conversation `history` and requesting real SSE streaming
/// (`stream: true`), while remaining compatible with JSON responses.
#[allow(clippy::too_many_arguments)]
pub fn run_remote_server_chat_turn(
    server_url: &str,
    history: &[Message],
    conversation_id: &str,
    cwd: &Path,
    model: &str,
    profile: ToolProfile,
    reasoning_effort: Option<&str>,
    include_workspace: bool,
    sink: &dyn EventSink,
    cancel: &CancelToken,
) -> Result<RemoteServerTurnResult, String> {
    let url = format!("{}/api/v4/agent/run", server_url.trim_end_matches('/'));
    let api_key = std::env::var("TOFU_API_KEY").unwrap_or_default();
    let messages_json = serialize_messages_for_remote(history);
    let mut payload = json!({
        "conversation_id": conversation_id,
        "model": model,
        "messages": messages_json,
        "stream": true,
        "trajectory": "summary",
    });
    if include_workspace {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("workspace".into(), json!(cwd.to_string_lossy()));
            obj.insert("profile".into(), json!(profile.as_str()));
        }
    }
    if let Some(eff) = reasoning_effort {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("reasoning_effort".into(), json!(eff));
        }
    }

    let mut req = ureq::post(&url)
        .set("Content-Type", "application/json")
        .set("Accept", "text/event-stream, application/json");
    if !api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {api_key}"));
    }
    let body_str = payload.to_string();
    let resp = match req.send_string(&body_str) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, resp)) => {
            let err_body = read_error_body_bounded(resp.into_reader(), MAX_ERROR_BODY_BYTES);
            return Err(format!("HTTP {code}: {err_body}"));
        }
        Err(e) => return Err(format!("request to {url} failed: {e}")),
    };

    let content_type = resp.content_type().to_ascii_lowercase();
    if content_type.contains("text/event-stream") {
        let mut reader = BufReader::new(resp.into_reader());
        return read_remote_sse_stream(&mut reader, sink, cancel);
    }

    // JSON response fallback (e.g., server executed synchronous builtin AgentRunner route)
    let resp_str =
        read_to_string_bounded(resp.into_reader(), MAX_FRAME_BODY_BYTES, "response body")
            .map_err(|e| format!("failed reading response: {e}"))?;
    let body: Value =
        serde_json::from_str(&resp_str).map_err(|e| format!("invalid JSON response: {e}"))?;
    let data = body.get("data").unwrap_or(&body);
    let text = data
        .get("output")
        .or_else(|| data.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !text.is_empty() {
        sink.publish(&json!({"type": "delta", "content": &text}));
    }
    let usage = data.get("usage").filter(|v| v.is_object()).cloned();
    if let Some(u) = &usage {
        sink.publish(&json!({"type": "usage", "usage": u}));
    }
    Ok(RemoteServerTurnResult {
        content: text,
        usage,
        cancelled: cancel.is_cancelled(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_remote_server_agent(
    server_url: &str,
    history: &[Message],
    conversation_id: &str,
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
        "conversation_id": conversation_id,
        "model": model,
        "messages": serialize_messages_for_remote(history),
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
        Ok(resp) => {
            match read_to_string_bounded(resp.into_reader(), MAX_FRAME_BODY_BYTES, "response body")
            {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("tofu run --server: failed reading response: {e}");
                    return 1;
                }
            }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let err_body = read_error_body_bounded(resp.into_reader(), MAX_ERROR_BODY_BYTES);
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

// ── `tofu run` Entry Point ───────────────────────────────────────────────────

/// Entry point for `tofu run` / `tofu-engine run` returning an `ExitCode`.
pub fn run_headless_cli(args: &[String]) -> ExitCode {
    ExitCode::from(run_headless_cli_code(args).clamp(0, 255) as u8)
}

#[derive(Debug, Clone)]
enum RunTimeMachineAction {
    Diff(Option<String>),
    Rewind(String),
    Tree {
        node_id: Option<String>,
        sync_workspace: bool,
    },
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
    let mut sandbox_mode = super::tools::os_sandbox::SandboxMode::Auto;
    let mut command_timeout: Option<std::time::Duration> = None;
    let mut server_url: Option<String> = None;
    let mut time_machine_action: Option<RunTimeMachineAction> = None;
    let mut sync_workspace_flag = false;
    let mut output_schema_path: Option<PathBuf> = None;
    let mut fork_node: Option<String> = None;
    let mut verify_cmd: Option<String> = None;
    let mut mcp_config_paths: Vec<PathBuf> = Vec::new();
    let mut hooks_config_path: Option<PathBuf> = None;
    let mut disable_auto_hooks = false;
    let mut enable_browser: Option<bool> = None;
    let mut browser_profile: Option<String> = None;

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
            "--diff" => {
                let maybe_node = args
                    .get(i + 1)
                    .filter(|next| !next.starts_with('-'))
                    .cloned();
                if maybe_node.is_some() {
                    i += 1;
                }
                time_machine_action = Some(RunTimeMachineAction::Diff(maybe_node));
            }
            "--rewind" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --rewind requires a session node ID");
                    return 2;
                }
                time_machine_action = Some(RunTimeMachineAction::Rewind(args[i].clone()));
            }
            "--tree" => {
                let maybe_node = args
                    .get(i + 1)
                    .filter(|next| !next.starts_with('-'))
                    .cloned();
                if maybe_node.is_some() {
                    i += 1;
                }
                time_machine_action = Some(RunTimeMachineAction::Tree {
                    node_id: maybe_node,
                    sync_workspace: false,
                });
            }
            "--sync-workspace" => {
                sync_workspace_flag = true;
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
            "--sandbox" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --sandbox requires auto|workspace|none");
                    return 2;
                }
                match super::tools::os_sandbox::SandboxMode::parse(&args[i]) {
                    Some(m) => sandbox_mode = m,
                    None => {
                        eprintln!(
                            "tofu run: invalid --sandbox {:?} (expected auto|workspace|none)",
                            args[i]
                        );
                        return 2;
                    }
                }
            }
            "--no-sandbox" => {
                sandbox_mode = super::tools::os_sandbox::SandboxMode::None;
            }
            "--command-timeout" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --command-timeout requires seconds (> 0)");
                    return 2;
                }
                match args[i].parse::<f64>() {
                    Ok(secs) if secs.is_finite() && secs > 0.0 => {
                        match std::time::Duration::try_from_secs_f64(secs) {
                            Ok(d) => command_timeout = Some(d),
                            Err(_) => {
                                eprintln!("tofu run: invalid --command-timeout {:?}", args[i]);
                                return 2;
                            }
                        }
                    }
                    _ => {
                        eprintln!("tofu run: invalid --command-timeout {:?}", args[i]);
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
            "--output-schema" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --output-schema requires a JSON Schema file path");
                    return 2;
                }
                output_schema_path = Some(PathBuf::from(&args[i]));
            }
            "--fork" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --fork requires a session node ID");
                    return 2;
                }
                fork_node = Some(args[i].clone());
            }
            "--verify-cmd" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --verify-cmd requires a shell command string");
                    return 2;
                }
                verify_cmd = Some(args[i].clone());
            }
            "--mcp-config" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --mcp-config requires a file path");
                    return 2;
                }
                mcp_config_paths.push(PathBuf::from(&args[i]));
            }
            "--browser" => {
                enable_browser = Some(true);
            }
            "--no-browser" => {
                enable_browser = Some(false);
            }
            "--browser-profile" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --browser-profile requires a profile name or 'ephemeral'");
                    return 2;
                }
                enable_browser = Some(true);
                browser_profile = Some(args[i].clone());
            }
            "--hooks" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu run: --hooks requires a hooks JSON file path");
                    return 2;
                }
                hooks_config_path = Some(PathBuf::from(&args[i]));
            }
            "--no-hooks" => {
                disable_auto_hooks = true;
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

    let workspace =
        cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();

    // Also accept `/diff`, `/rewind`, `/tree` passed as the prompt string on `tofu run`.
    if time_machine_action.is_none() {
        if let Some(ref p) = prompt {
            let trimmed = p.trim();
            if trimmed.starts_with('/') {
                let mut parts = trimmed.split_whitespace();
                match parts.next() {
                    Some("/diff") => {
                        time_machine_action =
                            Some(RunTimeMachineAction::Diff(parts.next().map(str::to_owned)));
                    }
                    Some("/rewind") => {
                        if let Some(node) = parts.next() {
                            time_machine_action =
                                Some(RunTimeMachineAction::Rewind(node.to_owned()));
                        }
                    }
                    Some("/tree") => {
                        let node_id = parts
                            .next()
                            .filter(|s| !s.starts_with('-'))
                            .map(str::to_owned);
                        let sync =
                            trimmed.contains("--sync-workspace") || trimmed.contains("--sync");
                        time_machine_action = Some(RunTimeMachineAction::Tree {
                            node_id,
                            sync_workspace: sync,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    let checkpoint_store_root = session_path
        .as_ref()
        .and_then(|_| default_persistent_checkpoint_store_root(&workspace));
    let checkpoint_service = ShadowGitCheckpointService::new(checkpoint_store_root.clone());

    if let Some(mut action) = time_machine_action {
        if let RunTimeMachineAction::Tree {
            ref mut sync_workspace,
            ..
        } = action
        {
            *sync_workspace |= sync_workspace_flag;
        }
        let mut session = match session_path.as_ref() {
            Some(path) => match JsonlTreeSession::load(path.clone()) {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("tofu run: failed to load session {}: {e}", path.display());
                    return 1;
                }
            },
            None => None,
        };
        match action {
            RunTimeMachineAction::Diff(node) => {
                match execute_diff_command(
                    &workspace,
                    session.as_ref(),
                    &checkpoint_service,
                    node.as_deref(),
                    None,
                    mode == OutputMode::Text && color,
                ) {
                    Ok(rendered) => {
                        if mode == OutputMode::Json {
                            println!("{}", json!({ "type": "diff", "diff": rendered }));
                        } else {
                            println!("{rendered}");
                        }
                        return 0;
                    }
                    Err(err) => {
                        eprintln!("tofu run --diff: {err}");
                        return 1;
                    }
                }
            }
            RunTimeMachineAction::Rewind(node) => {
                let Some(sess) = session.as_mut() else {
                    eprintln!("tofu run --rewind requires --session <FILE.jsonl>");
                    return 2;
                };
                match execute_rewind_command(&workspace, sess, &checkpoint_service, &node) {
                    Ok((rewound, active_msgs)) => {
                        if mode == OutputMode::Json {
                            println!(
                                "{}",
                                json!({
                                    "type": "rewind",
                                    "node_id": node,
                                    "checkpoint_id": rewound.checkpoint_id,
                                    "tree_oid": rewound.tree_oid,
                                    "restored": rewound.restored,
                                    "removed": rewound.removed,
                                    "active_messages": active_msgs.len(),
                                })
                            );
                        } else {
                            println!(
                                "Rewound workspace to {} ({}) | restored={} removed={} | active_messages={}",
                                node,
                                rewound.checkpoint_id,
                                rewound.restored.len(),
                                rewound.removed.len(),
                                active_msgs.len()
                            );
                        }
                        return 0;
                    }
                    Err(err) => {
                        eprintln!("tofu run --rewind: {err}");
                        return 1;
                    }
                }
            }
            RunTimeMachineAction::Tree {
                node_id,
                sync_workspace,
            } => {
                let Some(sess) = session.as_mut() else {
                    eprintln!("tofu run --tree requires --session <FILE.jsonl>");
                    return 2;
                };
                if let Some(target) = node_id {
                    if sync_workspace {
                        match execute_rewind_command(&workspace, sess, &checkpoint_service, &target)
                        {
                            Ok((rewound, msgs)) => {
                                println!(
                                    "Checked out {} and synced workspace ({}, restored={}, removed={}, active_messages={})",
                                    target,
                                    rewound.checkpoint_id,
                                    rewound.restored.len(),
                                    rewound.removed.len(),
                                    msgs.len()
                                );
                                return 0;
                            }
                            Err(err) => {
                                eprintln!("tofu run --tree: {err}");
                                return 1;
                            }
                        }
                    } else if sess.checkout_node(&target) {
                        println!(
                            "Checked out {} ({} active messages)",
                            target,
                            sess.active_branch_messages().len()
                        );
                        return 0;
                    } else {
                        eprintln!("tofu run --tree: unknown node {target:?}");
                        return 1;
                    }
                } else {
                    print!("{}", sess.render_tree());
                    return 0;
                }
            }
        }
    }

    // Validate explicit `--output-schema`, `--hooks`, and `--mcp-config` files up front.
    let output_schema: Option<Value> = if let Some(ref schema_path) = output_schema_path {
        let raw = match read_regular_nofollow_to_string_bounded(schema_path, MAX_FRAME_BODY_BYTES) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "tofu run: failed to read --output-schema {}: {e}",
                    schema_path.display()
                );
                return 2;
            }
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() || v.is_boolean() => Some(v),
            Ok(_) => {
                eprintln!(
                    "tofu run: --output-schema {} must be a JSON Schema object",
                    schema_path.display()
                );
                return 2;
            }
            Err(e) => {
                eprintln!(
                    "tofu run: invalid JSON in --output-schema {}: {e}",
                    schema_path.display()
                );
                return 2;
            }
        }
    } else {
        None
    };

    if let Some(ref hooks_file) = hooks_config_path {
        if let Err(err) = super::hooks_declarative::DeclarativeHookConfig::load_file(hooks_file) {
            eprintln!("tofu run: --hooks: {err}");
            return 2;
        }
    }
    for mcp_file in &mcp_config_paths {
        let raw = match read_regular_nofollow_to_string_bounded(mcp_file, MAX_FRAME_BODY_BYTES) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "tofu run: failed to read --mcp-config {}: {e}",
                    mcp_file.display()
                );
                return 2;
            }
        };
        if let Err(err) = super::agent_runner::parse_standalone_mcp_config_json(&raw, mcp_file) {
            eprintln!("tofu run: --mcp-config: {err}");
            return 2;
        }
    }

    // Handle `--fork <NODE>` against `--session <FILE.jsonl>`.
    if fork_node.is_some() && session_path.is_none() {
        eprintln!("tofu run: --fork requires --session <FILE.jsonl>");
        return 2;
    }

    // Read piped stdin when prompt was omitted.
    if prompt.is_none() && !io::stdin().is_terminal() {
        match read_piped_stdin_prompt(io::stdin().lock()) {
            Ok(Some(buf)) => prompt = Some(buf),
            Ok(None) => {}
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                eprintln!("tofu run: failed reading stdin: {err}");
                return 2;
            }
            Err(_) => {}
        }
    }

    let model = model.unwrap_or_else(resolve_default_model);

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

    if let Some(ref target_node) = fork_node {
        if let Some(sess) = session.as_mut() {
            if sync_workspace_flag {
                if let Err(err) =
                    execute_rewind_command(&workspace, sess, &checkpoint_service, target_node)
                {
                    eprintln!("tofu run --fork: {err}");
                    return 1;
                }
            } else if !sess.checkout_node(target_node) {
                eprintln!("tofu run --fork: unknown session node {target_node:?}");
                return 1;
            }
            if prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
                if mode == OutputMode::Json {
                    println!(
                        "{}",
                        json!({
                            "type": "fork",
                            "session_id": sess.session_id(),
                            "forked_from": target_node,
                            "active_messages": sess.active_branch_messages().len(),
                        })
                    );
                } else {
                    println!(
                        "Forked session {} at node {} ({} active messages)",
                        sess.session_id(),
                        target_node,
                        sess.active_branch_messages().len()
                    );
                }
                return 0;
            }
        }
    }

    let Some(prompt_text) = prompt.filter(|s| !s.trim().is_empty()) else {
        eprintln!("tofu run: missing prompt (pass -p PROMPT, positional argument, or pipe stdin)");
        return 2;
    };

    let mut history: Vec<Message> = session
        .as_ref()
        .map(JsonlTreeSession::active_branch_messages)
        .unwrap_or_default();
    let (mut expanded_prompt, _) = expand_at_file_references(&prompt_text, &workspace);
    if let Some(ref schema) = output_schema {
        expanded_prompt.push_str(&format!(
            "\n\n<output_schema_requirement>\nReturn ONLY valid JSON conforming strictly to this JSON Schema (no surrounding prose):\n{schema}\n</output_schema_requirement>"
        ));
    }
    let user_msg = Message::text(Role::User, expanded_prompt);
    history.push(user_msg.clone());
    let prior_len = history.len();

    if let Some(ref srv) = server_url {
        let conv_id = session
            .as_ref()
            .map(|s| s.session_id().to_owned())
            .unwrap_or_else(|| format!("run-{}", std::process::id()));
        return run_remote_server_agent(
            srv,
            &history,
            &conv_id,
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
    let api_key = resolve_default_api_key(api_key_env.as_deref(), protocol, &provider_url);

    let mut run_cfg =
        StandaloneRunConfig::new(workspace.clone(), model.clone(), provider_url, api_key);
    run_cfg.protocol = protocol;
    run_cfg.profile = profile;
    run_cfg.reasoning_effort = reasoning_effort.map(str::to_owned);
    run_cfg.system_prompt = system_prompt;
    run_cfg.max_tokens = max_tokens;
    run_cfg.temperature = temperature;
    run_cfg.context_window = context_window;
    run_cfg.sandbox_mode = sandbox_mode;
    run_cfg.default_command_timeout = command_timeout;
    run_cfg.checkpoint_store_root = checkpoint_store_root;
    run_cfg.mcp_config_paths = mcp_config_paths;
    run_cfg.hooks_config_path = hooks_config_path;
    if disable_auto_hooks {
        run_cfg.enable_auto_hooks = Some(false);
    }
    let headless_browser_on = enable_browser.unwrap_or(profile == ToolProfile::Full);
    run_cfg.enable_headless_browser = headless_browser_on;
    if headless_browser_on {
        let prof_name = browser_profile.as_deref().unwrap_or("default");
        if !prof_name.eq_ignore_ascii_case("ephemeral") {
            let base = std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(".tofu").join("browser-profiles"))
                .unwrap_or_else(|_| std::env::temp_dir().join("tofu-browser-profiles"));
            run_cfg.browser_profile_dir = Some(base.join(prof_name));
        }
    }
    if let Some(sess) = session.as_ref() {
        run_cfg.conversation_id = sess.session_id().to_owned();
    }

    let runner = AgentRunner::new(run_cfg);
    let cancel = CancelToken::new();
    let signal_guard = HeadlessSignalGuard::install(&cancel);

    let ndjson_sink = (mode == OutputMode::Json).then(NdjsonEventSink::new);
    let text_sink = (mode == OutputMode::Text).then(|| {
        TuiStreamSink::new(
            false,
            io::stdout().is_terminal(),
            color,
            None,
            Arc::new(AtomicBool::new(false)),
        )
    });

    // Build `(wire_tools, wire_extras, system_prompt)` ONCE and reuse the exact
    // `PreparedSurface` inside `run_turn_with_prepared` (zero duplicate setup and
    // zero discarded `serde_json::to_string` allocation).
    let prepared_surface = runner.prepare_surface();
    if let Some(sink) = &ndjson_sink {
        let mut start_ev = json!({
            "type": "session_start",
            "timestamp": utc_rfc3339_now(),
            "session_id": runner.config().conversation_id,
            "model": model,
            "profile": profile.as_str(),
            "sandbox_mode": sandbox_mode.effective_str(),
            "cwd": workspace.to_string_lossy(),
            "wire_tools": prepared_surface.wire_tools.len(),
            "tool_schema_bytes": prepared_surface.tool_schema_bytes,
            "system_prompt_bytes": prepared_surface.system_prompt_bytes,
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

    let mut result =
        match runner.run_turn_with_prepared(prepared_surface, &history, sink_ref, None, &cancel) {
            Ok(res) => res,
            Err(err) => {
                if let Some(sess) = session.as_mut() {
                    let _ = sess.append_message(&user_msg);
                }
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
                        pending_background_acks: Vec::new(),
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

    // Automatic `--output-schema` JSON Schema validation + conformance retry loop.
    let mut post_check_error: Option<String> = None;
    if let Some(ref schema) = output_schema {
        if result.outcome.kind == TerminalKind::Done && !cancel.is_cancelled() {
            let mut schema_attempt = 0usize;
            loop {
                match extract_json_value_from_output(&result.output).and_then(|val| {
                    validate_json_against_schema(&val, schema)
                        .map(|()| val)
                        .map_err(|errs| errs.join("; "))
                }) {
                    Ok(valid_json) => {
                        if let Ok(normalized) = serde_json::to_string(&valid_json) {
                            result.output = normalized;
                        }
                        if let Some(sink) = &ndjson_sink {
                            sink.emit_line(&json!({
                                "type": "output_schema_check",
                                "timestamp": utc_rfc3339_now(),
                                "attempt": schema_attempt + 1,
                                "valid": true,
                            }));
                        }
                        break;
                    }
                    Err(validation_err) => {
                        if let Some(sink) = &ndjson_sink {
                            sink.emit_line(&json!({
                                "type": "output_schema_check",
                                "timestamp": utc_rfc3339_now(),
                                "attempt": schema_attempt + 1,
                                "valid": false,
                                "error": validation_err,
                            }));
                        }
                        if schema_attempt >= CONFORMANCE_RETRY_BUDGET || cancel.is_cancelled() {
                            post_check_error = Some(format!(
                                "--output-schema validation failed after {} attempt(s): {validation_err}",
                                schema_attempt + 1
                            ));
                            break;
                        }
                        schema_attempt += 1;
                        let mut retry_history: Vec<Message> = result
                            .outcome
                            .messages
                            .iter()
                            .filter(|m| m.role != Role::System)
                            .cloned()
                            .collect();
                        retry_history.push(Message::text(
                            Role::User,
                            format!(
                                "Your previous JSON output failed schema validation: {validation_err}\n\
                                 Respond ONLY with valid JSON strictly matching the required schema:\n{schema}"
                            ),
                        ));
                        match runner.run_turn(&retry_history, sink_ref, None, &cancel) {
                            Ok(next_res) => {
                                result = next_res;
                            }
                            Err(e) => {
                                post_check_error =
                                    Some(format!("--output-schema retry failed: {e}"));
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // Automatic `--verify-cmd <CMD>` post-turn verification + repair loop.
    if post_check_error.is_none() {
        if let Some(ref cmd_str) = verify_cmd {
            if result.outcome.kind == TerminalKind::Done && !cancel.is_cancelled() {
                let mut verify_attempt = 0usize;
                loop {
                    match run_verify_shell_command(&workspace, cmd_str, command_timeout, &cancel) {
                        Ok((code, stdout_txt, stderr_txt)) => {
                            let passed = code == 0;
                            if let Some(sink) = &ndjson_sink {
                                sink.emit_line(&json!({
                                    "type": "verify_cmd",
                                    "timestamp": utc_rfc3339_now(),
                                    "command": cmd_str,
                                    "attempt": verify_attempt + 1,
                                    "exit_code": code,
                                    "passed": passed,
                                    "stdout": stdout_txt,
                                    "stderr": stderr_txt,
                                }));
                            }
                            if passed {
                                break;
                            }
                            if verify_attempt >= CONFORMANCE_RETRY_BUDGET || cancel.is_cancelled() {
                                post_check_error = Some(format!(
                                    "--verify-cmd `{cmd_str}` failed (exit {code}) after {} attempt(s)",
                                    verify_attempt + 1
                                ));
                                break;
                            }
                            verify_attempt += 1;
                            let mut repair_history: Vec<Message> = result
                                .outcome
                                .messages
                                .iter()
                                .filter(|m| m.role != Role::System)
                                .cloned()
                                .collect();
                            repair_history.push(Message::text(
                                Role::User,
                                format!(
                                    "Verification command `{cmd_str}` failed with exit code {code}.\n\
                                     STDOUT:\n{stdout_txt}\n\
                                     STDERR:\n{stderr_txt}\n\
                                     Please diagnose and fix the failure cleanly."
                                ),
                            ));
                            match runner.run_turn(&repair_history, sink_ref, None, &cancel) {
                                Ok(next_res) => {
                                    result = next_res;
                                }
                                Err(e) => {
                                    post_check_error =
                                        Some(format!("--verify-cmd repair turn failed: {e}"));
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            post_check_error = Some(e);
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(err) = post_check_error {
        result.outcome.error_kind = Some("verification_failed".to_owned());
        result.outcome.error_detail = Some(err);
    }

    if let Some(sink) = &text_sink {
        sink.finish();
    }

    // Persist in exact sent wire order: optional Layer-4 meta block first,
    // then the user message (with pre-turn shadow-git checkpoint), then all new
    // assistant/tool messages (with post-turn shadow-git checkpoint on the leaf).
    if let Some(sess) = session.as_mut() {
        let pre_cp_id = result
            .pre_turn_checkpoint
            .as_ref()
            .map(|c| c.id.clone())
            .or_else(|| sess.active_leaf_checkpoint().map(str::to_owned));
        let non_system: Vec<&Message> = result
            .outcome
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .collect();
        let (meta_before, tail_after) = split_turn_session_tail(&non_system, prior_len, &user_msg);
        for msg in meta_before {
            let _ = sess.append_message_with_checkpoint(msg, None);
        }
        let _ = sess.append_message_with_checkpoint(&user_msg, pre_cp_id);
        let last_idx = tail_after.len().saturating_sub(1);
        let post_cp_id = result.workspace_checkpoint.as_ref().map(|c| c.id.clone());
        for (idx, msg) in tail_after.into_iter().enumerate() {
            let cp = if idx == last_idx {
                post_cp_id.clone()
            } else {
                None
            };
            let _ = sess.append_message_with_checkpoint(msg, cp);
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
                    "workspace_checkpoint_id": result.workspace_checkpoint.as_ref().map(|c| &c.id),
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
                        "workspace_checkpoint_id": result.workspace_checkpoint.as_ref().map(|c| &c.id),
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

// ── `tofu chat` Interactive TUI v2 Entry Point ───────────────────────────────

/// Entry point for `tofu chat` / `tofu-engine chat` returning an `ExitCode`.
pub fn run_chat_cli(args: &[String]) -> ExitCode {
    ExitCode::from(run_chat_cli_code(args).clamp(0, 255) as u8)
}

/// Entry point for `tofu chat` interactive terminal coding TUI v2 returning a
/// numeric exit code.
pub fn run_chat_cli_code(args: &[String]) -> i32 {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    run_chat_cli_with_reader(args, &mut reader, true)
}

/// Testable entry point for `tofu chat` driving the exact REPL loop from any
/// [`BufRead`] source (with `allow_tty = false` for deterministic non-TTY tests).
pub fn run_chat_cli_with_reader<R: BufRead>(
    args: &[String],
    reader: &mut R,
    allow_tty: bool,
) -> i32 {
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
    let mut fork_node: Option<String> = None;
    let mut mcp_config_paths: Vec<PathBuf> = Vec::new();
    let mut hooks_config_path: Option<PathBuf> = None;
    let mut disable_auto_hooks = false;
    let mut enable_browser: Option<bool> = None;
    let mut browser_profile: Option<String> = None;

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
            "--fork" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --fork requires a session node ID");
                    return 2;
                }
                fork_node = Some(args[i].clone());
            }
            "--mcp-config" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --mcp-config requires a file path");
                    return 2;
                }
                mcp_config_paths.push(PathBuf::from(&args[i]));
            }
            "--browser" => {
                enable_browser = Some(true);
            }
            "--no-browser" => {
                enable_browser = Some(false);
            }
            "--browser-profile" => {
                i += 1;
                if i >= args.len() {
                    eprintln!(
                        "tofu chat: --browser-profile requires a profile name or 'ephemeral'"
                    );
                    return 2;
                }
                enable_browser = Some(true);
                browser_profile = Some(args[i].clone());
            }
            "--hooks" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("tofu chat: --hooks requires a hooks JSON file path");
                    return 2;
                }
                hooks_config_path = Some(PathBuf::from(&args[i]));
            }
            "--no-hooks" => {
                disable_auto_hooks = true;
            }
            other => {
                eprintln!("tofu chat: unknown option {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    if let Some(ref hooks_file) = hooks_config_path {
        if let Err(err) = super::hooks_declarative::DeclarativeHookConfig::load_file(hooks_file) {
            eprintln!("tofu chat: --hooks: {err}");
            return 2;
        }
    }
    for mcp_file in &mcp_config_paths {
        let raw = match read_regular_nofollow_to_string_bounded(mcp_file, MAX_FRAME_BODY_BYTES) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "tofu chat: failed to read --mcp-config {}: {e}",
                    mcp_file.display()
                );
                return 2;
            }
        };
        if let Err(err) = super::agent_runner::parse_standalone_mcp_config_json(&raw, mcp_file) {
            eprintln!("tofu chat: --mcp-config: {err}");
            return 2;
        }
    }

    let explicit_cwd = cwd.is_some();
    let workspace =
        cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let model = model.unwrap_or_else(resolve_default_model);
    let provider_url = provider_url.unwrap_or_else(resolve_default_provider_url);
    let protocol = infer_protocol(&provider_url, &model, protocol_arg.as_deref());
    let api_key = resolve_default_api_key(api_key_env.as_deref(), protocol, &provider_url);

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
    if let Some(ref target_node) = fork_node {
        match fork_session_to_new_file(
            &session,
            &workspace,
            &model,
            profile.as_str(),
            Some(target_node.as_str()),
        ) {
            Ok(forked) => session = forked,
            Err(err) => {
                eprintln!("tofu chat --fork: {err}");
                return 1;
            }
        }
    }

    let checkpoint_store_root = default_persistent_checkpoint_store_root(&workspace);
    let mut run_cfg =
        StandaloneRunConfig::new(workspace.clone(), model.clone(), provider_url, api_key);
    run_cfg.protocol = protocol;
    run_cfg.profile = profile;
    run_cfg.reasoning_effort = reasoning_effort.map(str::to_owned);
    run_cfg.conversation_id = session.session_id().to_owned();
    run_cfg.checkpoint_store_root = checkpoint_store_root;
    run_cfg.mcp_config_paths = mcp_config_paths;
    run_cfg.hooks_config_path = hooks_config_path;
    if disable_auto_hooks {
        run_cfg.enable_auto_hooks = Some(false);
    }
    let headless_browser_on = enable_browser.unwrap_or(profile == ToolProfile::Full);
    run_cfg.enable_headless_browser = headless_browser_on;
    if headless_browser_on {
        let prof_name = browser_profile.as_deref().unwrap_or("default");
        if !prof_name.eq_ignore_ascii_case("ephemeral") {
            let base = std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(".tofu").join("browser-profiles"))
                .unwrap_or_else(|_| std::env::temp_dir().join("tofu-browser-profiles"));
            run_cfg.browser_profile_dir = Some(base.join(prof_name));
        }
    }
    let mut runner = AgentRunner::new(run_cfg);
    let checkpoint_service = runner.checkpoint_service();
    let mut plan_mode_active = false;
    let mut saved_disabled_tools: HashSet<String> = HashSet::new();
    let mut saved_system_prompt: Option<String> = None;

    let is_tty = allow_tty && io::stdin().is_terminal() && io::stderr().is_terminal();
    let color = is_tty && std::env::var_os("NO_COLOR").is_none();
    let pal = AnsiPalette::new(color);
    let approval_paused = Arc::new(AtomicBool::new(false));
    let approval_gate =
        require_approval.then(|| TerminalApprovalGate::new(Arc::clone(&approval_paused)));

    let status_metrics = Arc::new(Mutex::new(ChatStatusMetrics::new(
        runner.config().model.clone(),
        runner.config().reasoning_effort.clone(),
        runner.resolved_context_window(),
    )));

    let mut history = session.active_branch_messages();
    eprintln!(
        "{}ToFu chat{} | model={}{}{} | profile={} | reasoning={} | cwd={} | session={} ({} msgs)",
        pal.bold,
        pal.reset,
        pal.cyan,
        runner.config().model,
        pal.reset,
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
    eprintln!(
        "{}Type a message, @path to attach files, or /help (/diff, /rewind, /tree, /compact, /model, /reasoning, /cost, /exit).{}",
        pal.gray, pal.reset
    );

    let mut editor = TuiInputEditor::new(workspace.clone(), color);
    let mut turn_counter: u64 = 1;
    let mut exit_code: i32 = 0;

    loop {
        let status_line = if is_tty {
            let est_tokens = estimate_messages_tokens(&history);
            status_metrics
                .lock()
                .map(|m| m.format_status_bar(est_tokens, color))
                .unwrap_or_default()
        } else {
            String::new()
        };

        let raw_input = match editor.read_next(is_tty, reader, &status_line) {
            Ok(EditorEvent::Submit(text)) => text,
            Ok(EditorEvent::Eof) | Ok(EditorEvent::DoubleCtrlC) => break,
            Err(e) => {
                eprintln!("tofu chat: stdin error: {e}");
                break;
            }
        };
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            continue;
        }
        editor.record_history(trimmed);

        if trimmed.starts_with('/') {
            let mut parts = trimmed.split_whitespace();
            let cmd = parts.next().unwrap_or("");
            let arg1 = parts.next();
            let arg2 = parts.next();
            match cmd {
                "/exit" | "/quit" => break,
                "/help" => {
                    eprintln!("Commands:");
                    for spec in SLASH_COMMANDS {
                        if spec.args.is_empty() {
                            eprintln!("  {:28} {}", spec.name, spec.description);
                        } else {
                            let usage = format!("{} {}", spec.name, spec.args);
                            eprintln!("  {:28} {}", usage, spec.description);
                        }
                    }
                    eprintln!(
                        "Keys: Tab completes /commands & @paths | Alt+Enter / Ctrl-J / trailing \\ inserts newline | Ctrl-C / Esc cancels active turn | Ctrl-C x2 exits."
                    );
                    continue;
                }
                "/model" => {
                    if let Some(new_model) = arg1 {
                        runner.config_mut().model = new_model.to_owned();
                        let _ = session.append_model_change(new_model);
                        if let Ok(mut m) = status_metrics.lock() {
                            m.model = new_model.to_owned();
                            m.context_window = runner.resolved_context_window();
                        }
                        eprintln!("Switched model to {new_model}");
                    } else {
                        eprintln!("Current model: {}", runner.config().model);
                    }
                    continue;
                }
                "/profile" => {
                    if let Some(raw) = arg1 {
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
                    if let Some(raw) = arg1 {
                        if raw.eq_ignore_ascii_case("clear") || raw.eq_ignore_ascii_case("default")
                        {
                            runner.config_mut().reasoning_effort = None;
                            if let Ok(mut m) = status_metrics.lock() {
                                m.reasoning = None;
                            }
                            eprintln!("Cleared explicit reasoning effort (provider default).");
                        } else if let Some(eff) = parse_reasoning_effort(raw) {
                            runner.config_mut().reasoning_effort = Some(eff.to_owned());
                            if let Ok(mut m) = status_metrics.lock() {
                                m.reasoning = Some(eff.to_owned());
                            }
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
                "/cost" => {
                    let est_tokens = estimate_messages_tokens(&history);
                    if let Ok(m) = status_metrics.lock() {
                        println!("{}", m.format_cost_report(est_tokens));
                    }
                    continue;
                }
                "/session" => {
                    eprintln!(
                        "session_id={} path={} model={} profile={} reasoning={} leaf={} checkpoint={} active_messages={} entries={}",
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
                        session.active_leaf_checkpoint().unwrap_or("none"),
                        history.len(),
                        session.entry_count(),
                    );
                    continue;
                }
                "/clear" => {
                    let _ = session.reset_branch("user_clear");
                    history.clear();
                    runner.reset_context_ledger();
                    if let Ok(mut m) = status_metrics.lock() {
                        m.last_prompt_tokens = 0;
                    }
                    eprintln!("Started clean branch in session {}", session.session_id());
                    continue;
                }
                "/diff" => {
                    match execute_diff_command(
                        &workspace,
                        Some(&session),
                        &checkpoint_service,
                        arg1,
                        arg2,
                        color,
                    ) {
                        Ok(diff_text) => println!("{diff_text}"),
                        Err(err) => eprintln!("diff error: {err}"),
                    }
                    continue;
                }
                "/rewind" => {
                    let Some(node_id) = arg1 else {
                        eprintln!("Usage: /rewind <NODE_ID> (inspect nodes with /tree)");
                        continue;
                    };
                    match execute_rewind_command(
                        &workspace,
                        &mut session,
                        &checkpoint_service,
                        node_id,
                    ) {
                        Ok((rewound, new_history)) => {
                            history = new_history;
                            runner.reset_context_ledger();
                            runner.clear_read_tracker();
                            if let Ok(mut m) = status_metrics.lock() {
                                m.last_prompt_tokens = 0;
                            }
                            eprintln!(
                                "{}✓ Rewound workspace + conversation to {} ({}){} | restored={} removed={} | active_messages={}",
                                pal.green,
                                node_id,
                                rewound.checkpoint_id,
                                pal.reset,
                                rewound.restored.len(),
                                rewound.removed.len(),
                                history.len(),
                            );
                        }
                        Err(err) => eprintln!("rewind error: {err}"),
                    }
                    continue;
                }
                "/tree" => {
                    if let Some(node_id) = arg1 {
                        let sync_flag = matches!(arg2, Some("--sync-workspace" | "--sync" | "-s"));
                        let no_sync_flag = matches!(arg2, Some("--no-sync" | "--chat-only"));
                        if session.entry(node_id).is_none() {
                            eprintln!("Unknown node {node_id:?}");
                            continue;
                        }
                        let target_cp = session.checkpoint_for_node(node_id).map(str::to_owned);
                        let workspace_differs = target_cp.as_deref().is_some_and(|cp| {
                            !checkpoint_service
                                .workspace_matches_checkpoint(&workspace, cp)
                                .unwrap_or(true)
                        });
                        let should_sync = if sync_flag {
                            true
                        } else if no_sync_flag || !workspace_differs {
                            false
                        } else if is_tty {
                            let mut err = io::stderr();
                            let _ = write!(
                                err,
                                "Node {node_id} has workspace checkpoint {} which differs from disk. Sync workspace files too? [y/N]: ",
                                target_cp.as_deref().unwrap_or("")
                            );
                            let _ = err.flush();
                            let mut ans = String::new();
                            read_line_bounded(reader, &mut ans, MAX_FRAME_BODY_BYTES).is_ok()
                                && matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                        } else {
                            false
                        };
                        if should_sync {
                            match execute_rewind_command(
                                &workspace,
                                &mut session,
                                &checkpoint_service,
                                node_id,
                            ) {
                                Ok((rewound, new_history)) => {
                                    history = new_history;
                                    runner.reset_context_ledger();
                                    runner.clear_read_tracker();
                                    eprintln!(
                                        "Checked out {node_id} and restored workspace ({}, restored={}, removed={}, {} active messages)",
                                        rewound.checkpoint_id,
                                        rewound.restored.len(),
                                        rewound.removed.len(),
                                        history.len()
                                    );
                                }
                                Err(err) => eprintln!("tree sync error: {err}"),
                            }
                        } else if session.checkout_node(node_id) {
                            history = session.active_branch_messages();
                            runner.reset_context_ledger();
                            if workspace_differs {
                                eprintln!(
                                    "Checked out {node_id} ({} active messages). Workspace differs from {}; run `/rewind {node_id}` or `/tree {node_id} --sync-workspace` to restore files.",
                                    history.len(),
                                    target_cp.as_deref().unwrap_or("checkpoint"),
                                );
                            } else {
                                eprintln!(
                                    "Checked out node {node_id} ({} active messages)",
                                    history.len()
                                );
                            }
                        }
                    } else {
                        print!("{}", session.render_tree());
                    }
                    continue;
                }
                "/fork" => {
                    let current_model = runner.config().model.clone();
                    let current_profile = runner.config().profile.as_str().to_owned();
                    match fork_session_to_new_file(
                        &session,
                        &workspace,
                        &current_model,
                        &current_profile,
                        arg1,
                    ) {
                        Ok(forked) => {
                            let new_id = forked.session_id().to_owned();
                            let new_path = forked.path().display().to_string();
                            history = forked.active_branch_messages();
                            session = forked;
                            runner.config_mut().conversation_id = new_id.clone();
                            runner.reset_context_ledger();
                            eprintln!(
                                "{}✓ Forked into session {} ({}) | {} active messages{}",
                                pal.green,
                                new_id,
                                new_path,
                                history.len(),
                                pal.reset
                            );
                        }
                        Err(err) => eprintln!("fork error: {err}"),
                    }
                    continue;
                }
                "/mcp" => {
                    if matches!(arg1, Some("reload" | "refresh")) {
                        let _ = runner.reload_mcp();
                        eprintln!("Reloaded MCP servers.");
                    }
                    println!("{}", runner.mcp_summary());
                    continue;
                }
                "/hooks" => {
                    if matches!(arg1, Some("reload" | "refresh")) {
                        match runner.reload_declarative_hooks() {
                            Ok(_) => eprintln!("Reloaded declarative hooks."),
                            Err(err) => eprintln!("hooks reload error: {err}"),
                        }
                    }
                    println!("{}", runner.hooks_summary());
                    continue;
                }
                "/plan" => {
                    let desired = match arg1.map(|s| s.to_ascii_lowercase()).as_deref() {
                        Some("on" | "enable" | "true") => Some(true),
                        Some("off" | "disable" | "false") => Some(false),
                        Some("status") => None,
                        None => Some(!plan_mode_active),
                        Some(other) => {
                            eprintln!("Usage: /plan [on|off|status] (got {other:?})");
                            continue;
                        }
                    };
                    if let Some(enable) = desired {
                        if enable && !plan_mode_active {
                            saved_disabled_tools = runner.config().disabled_tools.clone();
                            saved_system_prompt = runner.config().system_prompt.clone();
                            for tool in PLAN_MODE_MUTATING_TOOLS {
                                runner
                                    .config_mut()
                                    .disabled_tools
                                    .insert((*tool).to_owned());
                            }
                            let combined_sys = match saved_system_prompt.as_deref() {
                                Some(base) if !base.trim().is_empty() => {
                                    format!("{base}\n\n{PLAN_MODE_SYSTEM_NOTE}")
                                }
                                _ => PLAN_MODE_SYSTEM_NOTE.to_owned(),
                            };
                            runner.config_mut().system_prompt = Some(combined_sys);
                            runner.reset_context_ledger();
                            plan_mode_active = true;
                            eprintln!(
                                "{}Plan Mode ON{} (workspace-mutating tools disabled).",
                                pal.cyan, pal.reset
                            );
                        } else if !enable && plan_mode_active {
                            runner.config_mut().disabled_tools = saved_disabled_tools.clone();
                            runner.config_mut().system_prompt = saved_system_prompt.clone();
                            runner.reset_context_ledger();
                            plan_mode_active = false;
                            eprintln!(
                                "{}Plan Mode OFF{} (workspace tools restored).",
                                pal.green, pal.reset
                            );
                        } else {
                            eprintln!(
                                "Plan Mode is already {}.",
                                if plan_mode_active { "ON" } else { "OFF" }
                            );
                        }
                    } else {
                        eprintln!(
                            "Plan Mode: {}",
                            if plan_mode_active {
                                "ON (read-only)"
                            } else {
                                "OFF"
                            }
                        );
                    }
                    continue;
                }
                "/compact" => {
                    if history.len() <= 2 {
                        eprintln!("History is already compact ({} messages).", history.len());
                        continue;
                    }
                    let cancel = CancelToken::new();
                    let signal_guard = HeadlessSignalGuard::install(&cancel);
                    let active_cp = session.active_leaf_checkpoint().map(str::to_owned);
                    eprintln!(
                        "Compacting {} messages via structured tofu-compaction pipeline...",
                        history.len()
                    );
                    match runner.compact_history(&history, &cancel) {
                        Ok(compacted) => {
                            let _ = session.append_compaction_with_checkpoint(
                                &compacted.summary,
                                compacted.dropped_messages,
                                active_cp,
                            );
                            history = session.active_branch_messages();
                            if let Ok(mut m) = status_metrics.lock() {
                                m.last_prompt_tokens = compacted.tokens_after;
                            }
                            let mode_note = if compacted.used_fallback {
                                " (deterministic evidence fallback)"
                            } else {
                                ""
                            };
                            eprintln!(
                                "{}✓ Compacted {} messages (~{} -> ~{} tokens){mode_note}.{}",
                                pal.green,
                                compacted.dropped_messages,
                                compacted.tokens_before,
                                compacted.tokens_after,
                                pal.reset,
                            );
                        }
                        Err(err) => {
                            if signal_guard.is_sigterm() {
                                exit_code = 128 + signal_guard.received_signal().unwrap_or(15);
                                drop(signal_guard);
                                break;
                            }
                            eprintln!("Compaction aborted: {err}");
                        }
                    }
                    drop(signal_guard);
                    continue;
                }
                other => {
                    eprintln!("Unknown command {other:?} (try /help)");
                    continue;
                }
            }
        }

        // Expand `@path` workspace file references before dispatching the turn.
        let (expanded_prompt, attached_files) = expand_at_file_references(trimmed, &workspace);
        if !attached_files.is_empty() {
            eprintln!(
                "{}Attached: {}{}",
                pal.gray,
                attached_files.join(", "),
                pal.reset
            );
        }

        let user_msg = Message::text(Role::User, expanded_prompt);
        history.push(user_msg.clone());
        let prior_len = history.len();

        let cancel = CancelToken::new();
        let signal_guard = HeadlessSignalGuard::install(&cancel);
        let esc_guard = TurnEscCancelGuard::start(
            is_tty,
            &cancel,
            Arc::clone(&approval_paused),
            approval_gate.is_some(),
        );
        let sink = TuiStreamSink::new(
            true,
            is_tty,
            color,
            Some(Arc::clone(&status_metrics)),
            Arc::clone(&approval_paused),
        );

        if let Some(ref srv) = server_url {
            let remote_res = run_remote_server_chat_turn(
                srv,
                &history,
                session.session_id(),
                &workspace,
                &runner.config().model,
                runner.config().profile,
                runner.config().reasoning_effort.as_deref(),
                explicit_cwd,
                &sink,
                &cancel,
            );
            sink.finish();
            drop(esc_guard);
            let is_sigterm = signal_guard.is_sigterm();
            let sig_code = signal_guard.received_signal();
            drop(signal_guard);

            match remote_res {
                Ok(res) => {
                    if !sink.streamed_text() && !res.content.is_empty() {
                        print!("{}", res.content);
                    }
                    println!();
                    let active_cp = session.active_leaf_checkpoint().map(str::to_owned);
                    let _ = session.append_message_with_checkpoint(&user_msg, active_cp.clone());
                    if !res.content.is_empty() {
                        let asst = Message::text(Role::Assistant, res.content);
                        let _ = session.append_message_with_checkpoint(&asst, active_cp);
                        history.push(asst);
                    }
                    if res.cancelled || cancel.is_cancelled() {
                        if is_sigterm {
                            exit_code = 128 + sig_code.unwrap_or(15);
                            break;
                        }
                        eprintln!(
                            "{}[Interrupted — returned to prompt]{}",
                            pal.yellow, pal.reset
                        );
                    }
                }
                Err(err) => {
                    history.pop();
                    if is_sigterm {
                        exit_code = 128 + sig_code.unwrap_or(15);
                        break;
                    }
                    if cancel.is_cancelled() {
                        eprintln!(
                            "{}[Interrupted — returned to prompt]{}",
                            pal.yellow, pal.reset
                        );
                    } else {
                        eprintln!("\n{}Error:{} {err}", pal.red, pal.reset);
                    }
                }
            }
            continue;
        }

        runner.config_mut().task_id = format!("{}-t{turn_counter}", session.session_id());
        turn_counter += 1;

        let gate_ref = approval_gate.as_ref().map(|g| g as &dyn ApprovalGatePort);
        let turn_res = runner.run_turn(&history, Some(&sink), gate_ref, &cancel);
        sink.finish();
        drop(esc_guard);
        let is_sigterm = signal_guard.is_sigterm();
        let sig_code = signal_guard.received_signal();
        drop(signal_guard);

        match turn_res {
            Ok(result) => {
                if !sink.streamed_text() && !result.output.is_empty() {
                    let mut fmt = MarkdownStreamFormatter::new(color);
                    let rendered = fmt.push(&result.output);
                    let tail = fmt.finish();
                    print!("{rendered}{tail}");
                }
                if sink.streamed_text() || !result.output.is_empty() {
                    println!();
                }
                if let Ok(mut m) = status_metrics.lock() {
                    m.record_turn_totals(&result.outcome.usage_totals);
                }
                let pre_cp_id = result
                    .pre_turn_checkpoint
                    .as_ref()
                    .map(|c| c.id.clone())
                    .or_else(|| session.active_leaf_checkpoint().map(str::to_owned));
                let non_system: Vec<Message> = result
                    .outcome
                    .messages
                    .into_iter()
                    .filter(|m| m.role != Role::System)
                    .collect();
                // Persist in exact sent wire order (`<system_turn_context>` meta
                // before its user prompt, then assistant/tool/recovery messages)
                // so `--resume` replays the same ordered prefix.
                let non_system_refs: Vec<&Message> = non_system.iter().collect();
                let (meta_before, tail_after) =
                    split_turn_session_tail(&non_system_refs, prior_len, &user_msg);
                for msg in meta_before {
                    let _ = session.append_message_with_checkpoint(msg, None);
                }
                let _ = session.append_message_with_checkpoint(&user_msg, pre_cp_id);
                let last_idx = tail_after.len().saturating_sub(1);
                let post_cp_id = result.workspace_checkpoint.as_ref().map(|c| c.id.clone());
                for (idx, msg) in tail_after.into_iter().enumerate() {
                    let cp = if idx == last_idx {
                        post_cp_id.clone()
                    } else {
                        None
                    };
                    let _ = session.append_message_with_checkpoint(msg, cp);
                }
                history = non_system;
                if let Some(cp) = result.workspace_checkpoint.as_ref() {
                    eprintln!(
                        "{}Checkpoint {} captured ({} changed file(s)){}",
                        pal.gray, cp.id, cp.changed_files, pal.reset
                    );
                }
                if cancel.is_cancelled() || result.outcome.kind == TerminalKind::Aborted {
                    if is_sigterm {
                        exit_code = 128 + sig_code.unwrap_or(15);
                        break;
                    }
                    eprintln!(
                        "{}[Interrupted — returned to prompt]{}",
                        pal.yellow, pal.reset
                    );
                }
            }
            Err(err) => {
                history.pop();
                if is_sigterm {
                    exit_code = 128 + sig_code.unwrap_or(15);
                    break;
                }
                if cancel.is_cancelled() {
                    eprintln!(
                        "{}[Interrupted — returned to prompt]{}",
                        pal.yellow, pal.reset
                    );
                } else {
                    eprintln!("\n{}Error:{} {err}", pal.red, pal.reset);
                }
            }
        }
    }

    exit_code
}

#[cfg(test)]
mod sandbox_and_timeout_cli_tests {
    use super::*;

    #[test]
    fn ndjson_tool_end_preserves_failure_before_duplicate_completion() {
        for status in ["error", "rejected", "aborted", "done"] {
            let sink = NdjsonEventSink::new();
            let event = json!({"type":"tool_result", "toolCallId":"edit", "status":status});
            let end = sink.tool_end(&event).unwrap();
            assert_eq!(end["is_error"], status != "done");
            let complete =
                json!({"type":"tool_complete", "toolCallId":"edit", "isError":status!="done"});
            assert!(sink.tool_end(&complete).is_none());
        }
        let sink = NdjsonEventSink::new();
        assert!(sink
            .tool_end(&json!({"type":"tool_result","toolCallId":"x"}))
            .is_none());
        let end = sink
            .tool_end(&json!({"type":"tool_complete","toolCallId":"x","isError":true}))
            .unwrap();
        assert_eq!(end["is_error"], true);
        let explicit = sink
            .tool_end(&json!({"type":"tool_end","call_id":"y","status":"error","is_error":false}))
            .unwrap();
        assert_eq!(explicit["is_error"], false);
    }

    #[test]
    fn tofu_run_rejects_invalid_sandbox_and_command_timeout_flags() {
        assert_eq!(
            run_headless_cli_code(&["--sandbox".into(), "invalid-mode".into()]),
            2
        );
        assert_eq!(run_headless_cli_code(&["--sandbox".into()]), 2);
        assert_eq!(
            run_headless_cli_code(&["--command-timeout".into(), "0".into()]),
            2
        );
        assert_eq!(
            run_headless_cli_code(&["--command-timeout".into(), "-5".into()]),
            2
        );
        assert_eq!(
            run_headless_cli_code(&["--command-timeout".into(), "nan".into()]),
            2
        );
        assert_eq!(run_headless_cli_code(&["--command-timeout".into()]), 2);
        assert_eq!(run_headless_cli_code(&["--help".into()]), 0);
    }

    #[test]
    fn json_schema_validator_checks_types_required_enum_pattern_refs_and_nested() {
        let schema = json!({
            "type": "object",
            "required": ["status", "items"],
            "additionalProperties": false,
            "properties": {
                "status": { "type": "string", "enum": ["ok", "fail"] },
                "count": { "type": "integer", "minimum": 0 },
                "tag": { "type": "string", "pattern": "^v[0-9]+$" },
                "items": {
                    "type": "array",
                    "minItems": 1,
                    "items": { "$ref": "#/$defs/entry" }
                }
            },
            "$defs": {
                "entry": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string", "minLength": 2 }
                    }
                }
            }
        });

        let valid = json!({
            "status": "ok",
            "count": 3,
            "tag": "v12",
            "items": [{ "name": "alpha" }]
        });
        assert!(validate_json_against_schema(&valid, &schema).is_ok());

        let invalid = json!({
            "status": "unknown",
            "extra": true,
            "tag": "bad",
            "items": [{ "name": "x" }]
        });
        let errs = validate_json_against_schema(&invalid, &schema).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("enum")));
        assert!(errs.iter().any(|e| e.contains("additional property")));
        assert!(errs.iter().any(|e| e.contains("pattern")));
        assert!(errs.iter().any(|e| e.contains("minLength")));
    }

    #[test]
    fn ambient_provider_and_model_detection_handles_keys_and_local_server() {
        // Explicit override wins over ambient keys.
        let (url, model) = resolve_ambient_provider_and_model_with(
            |k| match k {
                "TOFU_PROVIDER_URL" => Some("https://custom.example/v1".into()),
                "TOFU_MODEL" => Some("my-model".into()),
                "ANTHROPIC_API_KEY" => Some("sk-ant".into()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(url, "https://custom.example/v1");
        assert_eq!(model, "my-model");

        // Ambient Anthropic key auto-selects Anthropic URL + Claude model.
        let (url, model) = resolve_ambient_provider_and_model_with(
            |k| (k == "ANTHROPIC_API_KEY").then(|| "sk-ant".into()),
            |_| None,
        );
        assert_eq!(url, "https://api.anthropic.com/v1");
        assert_eq!(model, "claude-sonnet-4-6");

        // Ambient Gemini key auto-selects Gemini endpoint + model.
        let (url, model) = resolve_ambient_provider_and_model_with(
            |k| (k == "GEMINI_API_KEY").then(|| "gem-key".into()),
            |_| None,
        );
        assert_eq!(url, "https://generativelanguage.googleapis.com/v1beta");
        assert_eq!(model, "gemini-3.8-flash");

        // Local running tofu-server detected when no cloud API keys are set.
        let (url, model) = resolve_ambient_provider_and_model_with(
            |_| None,
            |port| {
                (port == 15000).then(|| {
                    (
                        "http://127.0.0.1:15000/v1".to_owned(),
                        Some("local-tofu-model".to_owned()),
                    )
                })
            },
        );
        assert_eq!(url, "http://127.0.0.1:15000/v1");
        assert_eq!(model, "local-tofu-model");
    }

    #[test]
    fn output_schema_flag_retries_on_non_conformant_json_until_valid() {
        use std::net::TcpListener;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let ws =
            std::env::temp_dir().join(format!("tofu-schema-cli-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&ws).unwrap();
        let schema_path = ws.join("out.schema.json");
        fs::write(
            &schema_path,
            json!({
                "type": "object",
                "required": ["answer", "confidence"],
                "additionalProperties": false,
                "properties": {
                    "answer": { "type": "string" },
                    "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
                }
            })
            .to_string(),
        )
        .unwrap();

        let make_sse = |text: &str| {
            let c1 = json!({
                "id": "chatcmpl-s",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "test-model",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
            });
            let c2 = json!({
                "id": "chatcmpl-s",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            });
            format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let responses = vec![
            // Attempt 1: missing required `confidence` field -> must trigger automatic retry!
            make_sse("{\"answer\":\"partial\"}"),
            // Attempt 2: valid JSON conforming to schema -> succeeds!
            make_sse("```json\n{\"answer\":\"42\",\"confidence\":0.95}\n```"),
        ];
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cap_bg = Arc::clone(&captured);
        let srv = thread::spawn(move || {
            for sse in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end;
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        head_end = raw.len();
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        head_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..head_end]);
                let cl = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < head_end + cl {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                cap_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw[head_end..]).into_owned());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let code = run_headless_cli_code(&[
            "--cwd".into(),
            ws.to_string_lossy().into_owned(),
            "--provider-url".into(),
            format!("http://{addr}/v1"),
            "--model".into(),
            "test-model".into(),
            "--output-schema".into(),
            schema_path.to_string_lossy().into_owned(),
            "--mode".into(),
            "json".into(),
            "-p".into(),
            "Compute the answer".into(),
        ]);
        srv.join().unwrap();

        assert_eq!(code, 0, "--output-schema conformance retry must exit 0");
        let reqs = captured.lock().unwrap();
        assert_eq!(
            reqs.len(),
            2,
            "must issue 1 conformance retry after schema failure"
        );
        assert!(
            reqs[1].contains("missing required property") && reqs[1].contains("confidence"),
            "retry request must feed exact schema violation back to model: {}",
            reqs[1]
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn chat_slash_commands_include_fork_mcp_hooks_and_plan() {
        for name in ["/fork", "/mcp", "/hooks", "/plan"] {
            assert!(
                !complete_slash_commands(name).is_empty(),
                "slash command {name} must be registered for Tab completion & /help"
            );
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let ws =
            std::env::temp_dir().join(format!("tofu-chat-slash-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&ws).unwrap();
        let sess_path = ws.join("chat.jsonl");
        let input = b"/plan on\n/plan status\n/plan off\n/mcp\n/hooks\n/fork\n/exit\n";
        let mut cursor = io::Cursor::new(&input[..]);
        let code = run_chat_cli_with_reader(
            &[
                "--cwd".into(),
                ws.to_string_lossy().into_owned(),
                "--resume".into(),
                sess_path.to_string_lossy().into_owned(),
                "--provider-url".into(),
                "http://127.0.0.1:1/v1".into(),
                "--model".into(),
                "test-model".into(),
            ],
            &mut cursor,
            false,
        );
        assert_eq!(code, 0);
        let _ = fs::remove_dir_all(&ws);
    }
}

#[cfg(test)]
mod bounded_subprocess_tests {
    use super::*;

    #[test]
    fn collect_workspace_files_uses_git_and_rejects_truncated_output() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        assert!(Command::new("git")
            .current_dir(repo)
            .args(["init", "--quiet"])
            .status()
            .unwrap()
            .success());
        fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(repo.join("alpha.txt"), "a\n").unwrap();
        fs::write(repo.join("beta_long_filename.txt"), "b\n").unwrap();
        fs::write(repo.join("ignored.log"), "skip\n").unwrap();

        let cmd = build_workspace_ls_files_command(repo);
        assert!(cmd.get_envs().any(|(k, v)| {
            k == "GIT_TERMINAL_PROMPT" && v.and_then(|s| s.to_str()) == Some("0")
        }));

        let files = collect_workspace_files(repo);
        assert_eq!(
            files,
            vec![".gitignore", "alpha.txt", "beta_long_filename.txt"]
        );

        // Tight cap forces truncation: git helper must return None and caller falls back to walk.
        assert!(collect_workspace_files_via_git_bounded(repo, Duration::from_secs(5), 4).is_none());
        let walked = collect_workspace_files_bounded(repo, Duration::from_secs(5), 4);
        assert!(walked.contains(&"alpha.txt".to_owned()), "{walked:?}");
        assert!(
            walked.contains(&"beta_long_filename.txt".to_owned()),
            "{walked:?}"
        );
        assert!(walked.contains(&"ignored.log".to_owned()), "{walked:?}");
    }

    #[cfg(unix)]
    #[test]
    fn run_verify_shell_command_bounds_streams_timeout_overflow_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();

        // Basic parity with no timeout.
        let (code, out, err) = run_verify_shell_command_bounded(
            dir.path(),
            "printf 'ok\\n'; printf 'warn\\n' >&2",
            None,
            1024,
            &cancel,
        )
        .unwrap();
        assert_eq!((code, out.as_str(), err.as_str()), (0, "ok\n", "warn\n"));

        // Non-zero exit preserved.
        let (code, _, _) =
            run_verify_shell_command_bounded(dir.path(), "exit 7", None, 1024, &cancel).unwrap();
        assert_eq!(code, 7);

        // Stdin closed to EOF immediately, even if caller configured a live pipe writer.
        let (code, out, _) =
            run_verify_shell_command_bounded(dir.path(), "cat", None, 1024, &cancel).unwrap();
        assert_eq!((code, out.as_str()), (0, ""));
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut cat = Command::new("/bin/cat");
        cat.stdin(Stdio::from(reader));
        let cat_out = run_bounded_streams_without_timeout(
            &mut cat,
            1024,
            Duration::from_millis(REAP_GRACE_MS),
            &cancel,
            "test_verify_stdin_null",
        )
        .expect("unbounded-timeout verify runner must force Stdio::null()");
        assert!(cat_out.status.success());
        assert!(cat_out.stdout.is_empty());

        // Oversized stdout/stderr capped at max_stream_bytes for both None and Some(timeout).
        let cap = 64usize;
        let noisy = "dd if=/dev/zero bs=1024 count=4 2>/dev/null | tr '\\0' 'o'; \
                     dd if=/dev/zero bs=1024 count=4 2>/dev/null | tr '\\0' 'e' >&2";
        for timeout in [None, Some(Duration::from_secs(5)), Some(Duration::MAX)] {
            let (code, out, err) =
                run_verify_shell_command_bounded(dir.path(), noisy, timeout, cap, &cancel).unwrap();
            assert_eq!(code, 0, "timeout={timeout:?}");
            assert_eq!(out.len(), cap, "stdout not capped for timeout={timeout:?}");
            assert_eq!(err.len(), cap, "stderr not capped for timeout={timeout:?}");
        }

        // Explicit timeout kills hung command and reports clear timeout error.
        let start = Instant::now();
        let err = run_verify_shell_command_bounded(
            dir.path(),
            "sleep 1",
            Some(Duration::from_millis(80)),
            1024,
            &cancel,
        )
        .expect_err("explicit timeout must stop hung verify command");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_millis(1200));

        // Cancel stops unbounded-timeout verify command promptly.
        let cancel_req = CancelToken::new();
        let trigger = cancel_req.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            trigger.cancel("test_cancel");
        });
        let c_start = Instant::now();
        let err = run_verify_shell_command_bounded(dir.path(), "sleep 1", None, 1024, &cancel_req)
            .expect_err("cancelled verify command must terminate");
        handle.join().unwrap();
        assert!(err.contains("cancelled"), "unexpected error: {err}");
        assert!(c_start.elapsed() < Duration::from_millis(1200));
    }

    fn spawn_canned_http_server(
        headers: &'static str,
        prefix: &'static [u8],
        fill_byte: u8,
        fill_len: usize,
        suffix: &'static [u8],
    ) -> (String, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let Ok(n) = stream.read(&mut tmp) else {
                    return;
                };
                if n == 0 {
                    return;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_text = String::from_utf8_lossy(&req_buf[..header_end]);
            let content_len: usize = header_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("content-length") {
                        v.trim().parse().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while req_buf.len() < header_end + content_len {
                let Ok(n) = stream.read(&mut tmp) else {
                    return;
                };
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
            }
            if stream.write_all(headers.as_bytes()).is_err() || stream.write_all(prefix).is_err() {
                return;
            }
            let chunk = [fill_byte; 8192];
            let mut rem = fill_len;
            while rem > 0 {
                let n = rem.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    return;
                }
                rem -= n;
            }
            let _ = stream.write_all(suffix);
            let _ = stream.flush();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn w30_remote_chat_turn_bounds_sse_error_and_json_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let sink = crate::engine::ports::NullEventSink;
        let cancel = CancelToken::new();
        let max_err = MAX_ERROR_BODY_BYTES;
        let max_frame = MAX_FRAME_BODY_BYTES;

        // 1. HTTP error body stops at MAX_ERROR_BODY_BYTES.
        let (url, server) = spawn_canned_http_server(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n",
            b"",
            b'E',
            max_err + 4096,
            b"",
        );
        let err = run_remote_server_chat_turn(
            &url,
            &[],
            "conv-err",
            dir.path(),
            "test-model",
            ToolProfile::Full,
            None,
            false,
            &sink,
            &cancel,
        )
        .expect_err("HTTP 500 must fail");
        server.join().unwrap();
        let body = err
            .strip_prefix("HTTP 500: ")
            .unwrap_or_else(|| panic!("unexpected HTTP 500 error prefix: {err}"));
        assert_eq!(body.len(), max_err);

        // 2. SSE frame exceeding MAX_FRAME_BODY_BYTES is rejected.
        let (url, server) = spawn_canned_http_server(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            b"data: ",
            b'a',
            max_frame + 128,
            b"\n",
        );
        let err = run_remote_server_chat_turn(
            &url,
            &[],
            "conv-sse",
            dir.path(),
            "test-model",
            ToolProfile::Full,
            None,
            false,
            &sink,
            &cancel,
        )
        .expect_err("oversized SSE frame must fail");
        server.join().unwrap();
        assert!(
            err.contains("exceeds maximum length"),
            "unexpected error: {err}"
        );

        // 3. JSON fallback body exceeding MAX_FRAME_BODY_BYTES is rejected (kept under ureq's 10 MiB default).
        let (url, server) = spawn_canned_http_server(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            b"{\"output\":\"",
            b'j',
            max_frame,
            b"\"}",
        );
        let err = run_remote_server_chat_turn(
            &url,
            &[],
            "conv-json",
            dir.path(),
            "test-model",
            ToolProfile::Full,
            None,
            false,
            &sink,
            &cancel,
        )
        .expect_err("oversized JSON response must fail");
        server.join().unwrap();
        assert!(
            err.contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
    }

    struct CountingReader {
        prefix: Vec<u8>,
        fill_len: usize,
        suffix: Vec<u8>,
        pos: usize,
        consumed: Arc<std::sync::atomic::AtomicUsize>,
        scratch: [u8; 1024],
    }

    impl CountingReader {
        fn repeating(
            prefix: &[u8],
            fill_byte: u8,
            fill_len: usize,
            suffix: &[u8],
        ) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
            let consumed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    prefix: prefix.to_vec(),
                    fill_len,
                    suffix: suffix.to_vec(),
                    pos: 0,
                    consumed: Arc::clone(&consumed),
                    scratch: [fill_byte; 1024],
                },
                consumed,
            )
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for CountingReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let fill_end = self.prefix.len().saturating_add(self.fill_len);
            if self.pos < self.prefix.len() {
                Ok(&self.prefix[self.pos..])
            } else if self.pos < fill_end {
                let rem = (fill_end - self.pos).min(self.scratch.len());
                Ok(&self.scratch[..rem])
            } else {
                let soff = self.pos - fill_end;
                if soff < self.suffix.len() {
                    Ok(&self.suffix[soff..])
                } else {
                    Ok(&[])
                }
            }
        }

        fn consume(&mut self, amt: usize) {
            self.pos = self.pos.saturating_add(amt);
            self.consumed.fetch_add(amt, Ordering::Relaxed);
        }
    }

    #[test]
    fn w30_read_line_bounded_enforces_limit_and_utf8_boundary() {
        // Exact max_bytes (including newline) succeeds and appends to `out`.
        let (mut reader, consumed) = CountingReader::repeating(b"hell\nrest", 0, 0, b"");
        let mut out = "pre:".to_owned();
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 5);
        assert_eq!(out, "pre:hell\n");
        assert_eq!(consumed.load(Ordering::Relaxed), 5);

        // Next line at EOF returns exact bytes, then 0 without modifying `out`.
        out.clear();
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 4);
        assert_eq!(out, "rest");
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 0);
        assert_eq!(out, "rest");

        // `max_bytes + 1` rejects without consuming past `max_bytes + 1`.
        let (mut reader, consumed) = CountingReader::repeating(b"", b'x', 4096, b"\n");
        out.clear();
        let err = read_line_bounded(&mut reader, &mut out, 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum length"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), 17);
        assert!(out.is_empty());

        // Multi-byte UTF-8 char split at the `max_bytes + 1` boundary reports
        // oversize rather than invalid UTF-8 (both 1-byte and 2-byte splits).
        let utf8_line = "abcde\u{754c}\n"; // 5 ASCII + 3-byte char + '\n'
        for limit in [5, 6] {
            let (mut reader, consumed) = CountingReader::repeating(utf8_line.as_bytes(), 0, 0, b"");
            let err = read_line_bounded(&mut reader, &mut out, limit).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("exceeds maximum length"), "{err}");
            assert_eq!(consumed.load(Ordering::Relaxed), limit + 1);
        }

        // Invalid UTF-8 strictly within `max_bytes` still reports InvalidData.
        let (mut reader, _) = CountingReader::repeating(&[0xff, 0xfe, b'\n'], 0, 0, b"");
        let err = read_line_bounded(&mut reader, &mut out, 8).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("UTF-8"), "{err}");

        // `max_bytes == 0` returns Ok(0) at EOF and rejects any non-empty byte.
        let (mut empty, _) = CountingReader::repeating(b"", 0, 0, b"");
        assert_eq!(read_line_bounded(&mut empty, &mut out, 0).unwrap(), 0);
        let (mut one, consumed) = CountingReader::repeating(b"\n", 0, 0, b"");
        assert_eq!(
            read_line_bounded(&mut one, &mut out, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(consumed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn w30_bounded_sse_error_body_and_stdin_stop_at_limits() {
        let sink = crate::engine::ports::NullEventSink;
        let cancel = CancelToken::new();

        // Normal SSE stream succeeds.
        let (mut ok_sse, _) = CountingReader::repeating(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\ndata: [DONE]\n",
            0,
            0,
            b"",
        );
        let res = read_remote_sse_stream(&mut ok_sse, &sink, &cancel).unwrap();
        assert_eq!(res.content, "hi");
        assert!(!res.cancelled);

        // SSE frame exceeding MAX_FRAME_BODY_BYTES stops consuming at MAX_FRAME_BODY_BYTES + 1.
        let (mut big_sse, consumed) =
            CountingReader::repeating(b"data: ", b'a', MAX_FRAME_BODY_BYTES + 4096, b"\n");
        let err = read_remote_sse_stream(&mut big_sse, &sink, &cancel)
            .expect_err("oversized SSE frame must fail");
        assert!(err.contains("exceeds maximum length"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), MAX_FRAME_BODY_BYTES + 1);

        // Error body stops consuming at MAX_ERROR_BODY_BYTES and decodes split UTF-8 lossily.
        let (big_err, consumed) =
            CountingReader::repeating(b"", b'e', MAX_ERROR_BODY_BYTES + 4096, b"");
        let snippet = read_error_body_bounded(big_err, MAX_ERROR_BODY_BYTES);
        assert_eq!(snippet.len(), MAX_ERROR_BODY_BYTES);
        assert_eq!(consumed.load(Ordering::Relaxed), MAX_ERROR_BODY_BYTES);

        let (utf8_err, consumed) = CountingReader::repeating("a\u{754c}".as_bytes(), 0, 0, b"");
        let lossy = read_error_body_bounded(utf8_err, 2);
        assert_eq!(consumed.load(Ordering::Relaxed), 2);
        assert!(lossy.starts_with('a'));

        // Piped stdin accepts whitespace (None) and valid text, and rejects > MAX_FRAME_BODY_BYTES.
        assert_eq!(read_piped_stdin_prompt(&b"   \n\t"[..]).unwrap(), None);
        assert_eq!(
            read_piped_stdin_prompt(&b"hello\n"[..]).unwrap().as_deref(),
            Some("hello\n")
        );
        let (big_stdin, consumed) =
            CountingReader::repeating(b"", b's', MAX_FRAME_BODY_BYTES + 4096, b"");
        let err = read_piped_stdin_prompt(big_stdin).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum size"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), MAX_FRAME_BODY_BYTES + 1);

        // `read_to_string_bounded` reports oversize before UTF-8 decoding at a multi-byte split.
        let (split_utf8, consumed) =
            CountingReader::repeating("abcde\u{754c}".as_bytes(), 0, 0, b"");
        let err = read_to_string_bounded(split_utf8, 6, "stdin").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum size"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), 7);

        let err = read_to_string_bounded(&[0xff, 0xfe][..], 8, "stdin").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    fn w32_padded_json(prefix: &[u8], suffix: &[u8], total: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(prefix);
        out.resize(total - suffix.len(), b' ');
        out.extend_from_slice(suffix);
        out
    }

    #[cfg(unix)]
    fn w32_run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w32_cli_configs_and_at_file_reject_symlink_fifo_and_oversize() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        let session_dir = dir.path().join("s.jsonl");
        fs::create_dir(&ws).unwrap();
        fs::create_dir(&session_dir).unwrap();
        let ws_s = ws.to_string_lossy().into_owned();
        let sess_s = session_dir.to_string_lossy().into_owned();
        let mkfifo = |p: &Path| {
            assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
        };

        let run_with = |flag: &str, path: &Path| {
            run_headless_cli_code(&[
                "--cwd".into(),
                ws_s.clone(),
                "--no-hooks".into(),
                "--model".into(),
                "m".into(),
                "--session".into(),
                sess_s.clone(),
                "-p".into(),
                "hi".into(),
                flag.into(),
                path.to_string_lossy().into_owned(),
            ])
        };
        let chat_with = |path: &Path| {
            let mut cursor = io::Cursor::new(b"/quit\n".as_slice());
            run_chat_cli_with_reader(
                &[
                    "--cwd".into(),
                    ws_s.clone(),
                    "--no-hooks".into(),
                    "--model".into(),
                    "m".into(),
                    "--provider-url".into(),
                    "http://127.0.0.1:1/v1".into(),
                    "--resume".into(),
                    sess_s.clone(),
                    "--mcp-config".into(),
                    path.to_string_lossy().into_owned(),
                ],
                &mut cursor,
                false,
            )
        };

        // --output-schema
        let schema_ok = dir.path().join("schema.json");
        fs::write(&schema_ok, r#"{"type":"object"}"#).unwrap();
        let schema_link = dir.path().join("schema-link.json");
        symlink(&schema_ok, &schema_link).unwrap();
        let schema_fifo = dir.path().join("schema.fifo");
        mkfifo(&schema_fifo);
        let schema_big = dir.path().join("schema-big.json");
        fs::write(
            &schema_big,
            w32_padded_json(br#"{"type":"object""#, b"}", MAX_FRAME_BODY_BYTES + 1),
        )
        .unwrap();
        assert_eq!(run_with("--output-schema", &schema_ok), 1);
        assert_eq!(run_with("--output-schema", &schema_link), 2);
        assert_eq!(run_with("--output-schema", &schema_big), 2);
        let (ws_c, sess_c, f_c) = (ws_s.clone(), sess_s.clone(), schema_fifo.clone());
        let code = w32_run_nonblocking(&schema_fifo, "--output-schema fifo", move || {
            run_headless_cli_code(&[
                "--cwd".into(),
                ws_c,
                "--no-hooks".into(),
                "--model".into(),
                "m".into(),
                "--session".into(),
                sess_c,
                "-p".into(),
                "hi".into(),
                "--output-schema".into(),
                f_c.to_string_lossy().into_owned(),
            ])
        });
        assert_eq!(code, 2);

        // --mcp-config (both `tofu run` and `tofu chat`)
        let mcp_ok = dir.path().join("mcp.json");
        fs::write(&mcp_ok, r#"{"mcpServers":{}}"#).unwrap();
        let mcp_link = dir.path().join("mcp-link.json");
        symlink(&mcp_ok, &mcp_link).unwrap();
        let mcp_fifo = dir.path().join("mcp.fifo");
        mkfifo(&mcp_fifo);
        let mcp_big = dir.path().join("mcp-big.json");
        fs::write(
            &mcp_big,
            w32_padded_json(br#"{"mcpServers":{}"#, b"}", MAX_FRAME_BODY_BYTES + 1),
        )
        .unwrap();
        assert_eq!(run_with("--mcp-config", &mcp_ok), 1);
        assert_eq!(run_with("--mcp-config", &mcp_link), 2);
        assert_eq!(run_with("--mcp-config", &mcp_big), 2);
        assert_eq!(chat_with(&mcp_ok), 1);
        assert_eq!(chat_with(&mcp_link), 2);
        assert_eq!(chat_with(&mcp_big), 2);
        let (ws_c, sess_c, f_c) = (ws_s.clone(), sess_s.clone(), mcp_fifo.clone());
        assert_eq!(
            w32_run_nonblocking(&mcp_fifo, "run --mcp-config fifo", move || {
                run_headless_cli_code(&[
                    "--cwd".into(),
                    ws_c,
                    "--no-hooks".into(),
                    "--model".into(),
                    "m".into(),
                    "--session".into(),
                    sess_c,
                    "-p".into(),
                    "hi".into(),
                    "--mcp-config".into(),
                    f_c.to_string_lossy().into_owned(),
                ])
            }),
            2
        );
        let (ws_c, sess_c, f_c) = (ws_s, sess_s, mcp_fifo.clone());
        assert_eq!(
            w32_run_nonblocking(&mcp_fifo, "chat --mcp-config fifo", move || {
                let mut cursor = io::Cursor::new(b"/quit\n".as_slice());
                run_chat_cli_with_reader(
                    &[
                        "--cwd".into(),
                        ws_c,
                        "--no-hooks".into(),
                        "--model".into(),
                        "m".into(),
                        "--provider-url".into(),
                        "http://127.0.0.1:1/v1".into(),
                        "--resume".into(),
                        sess_c,
                        "--mcp-config".into(),
                        f_c.to_string_lossy().into_owned(),
                    ],
                    &mut cursor,
                    false,
                )
            }),
            2
        );

        // @file expansion
        fs::write(ws.join("ok.txt"), "hi").unwrap();
        let (_, attached) = expand_at_file_references("@ok.txt", &ws);
        assert_eq!(attached, vec!["ok.txt"]);
        let big_at = ws.join("big.txt");
        fs::File::create(&big_at)
            .unwrap()
            .set_len((MAX_FRAME_BODY_BYTES + 1) as u64)
            .unwrap();
        let (_, attached) = expand_at_file_references("@big.txt", &ws);
        assert!(attached.is_empty(), "oversize @file must be skipped");
        let pipe_at = ws.join("pipe.txt");
        mkfifo(&pipe_at);
        let ws_bg = ws.clone();
        let (_, attached) = w32_run_nonblocking(&pipe_at, "@file fifo", move || {
            expand_at_file_references("@pipe.txt", &ws_bg)
        });
        assert!(attached.is_empty(), "FIFO @file must be skipped");
        let outside = dir.path().join("outside-secret.txt");
        fs::write(&outside, "secret").unwrap();
        symlink(&outside, ws.join("esc.txt")).unwrap();
        let (_, attached) = expand_at_file_references("@esc.txt", &ws);
        assert!(
            attached.is_empty(),
            "escaping symlink @file must be skipped"
        );
    }

    #[test]
    fn w32_http_probe_and_remote_agent_bound_responses() {
        use std::net::TcpListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let spawn_response = |status: &'static str, body: Vec<u8>| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                while let Ok((mut s, _)) = listener.accept() {
                    let mut req = [0u8; 4096];
                    if s.read(&mut req).unwrap_or(0) == 0 {
                        continue;
                    }
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&body);
                    let _ = s.flush();
                    break;
                }
            });
            (addr, handle)
        };

        let (ok_addr, h1) = spawn_response("200 OK", br#"{"data":[{"id":"ok-model"}]}"#.to_vec());
        let probed = probe_local_loopback_server(ok_addr.port());
        let _ = h1.join();
        assert_eq!(probed.and_then(|(_, m)| m).as_deref(), Some("ok-model"));

        let big_models = w32_padded_json(
            br#"{"data":[{"id":"big-model"}]"#,
            b"}",
            MAX_FRAME_BODY_BYTES + 1,
        );
        let (big_addr, h2) = spawn_response("200 OK", big_models);
        let probed = probe_local_loopback_server(big_addr.port());
        let _ = h2.join();
        assert_eq!(
            probed.and_then(|(_, m)| m),
            None,
            "oversize /v1/models must be ignored"
        );

        let big_agent = w32_padded_json(
            br#"{"data":{"output":"ok"}"#,
            b"}",
            MAX_FRAME_BODY_BYTES + 1,
        );
        let (ag_addr, h3) = spawn_response("200 OK", big_agent);
        let code = run_remote_server_agent(
            &format!("http://{ag_addr}"),
            &[],
            "c1",
            dir.path(),
            "m",
            ToolProfile::CodingWithSearch,
            None,
            OutputMode::Json,
            None,
        );
        let _ = h3.join();
        assert_eq!(code, 1, "oversize remote agent response must fail");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let err_addr = listener.local_addr().unwrap();
        let (rel_tx, rel_rx) = mpsc::channel::<()>();
        let h4 = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 4096];
                let _ = s.read(&mut req);
                let hdr = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&vec![b'e'; MAX_ERROR_BODY_BYTES * 2]);
                let _ = s.flush();
                let _ = rel_rx.recv_timeout(Duration::from_secs(5));
            }
        });
        let cwd = dir.path().to_path_buf();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let c = run_remote_server_agent(
                &format!("http://{err_addr}"),
                &[],
                "c2",
                &cwd,
                "m",
                ToolProfile::CodingWithSearch,
                None,
                OutputMode::Json,
                None,
            );
            let _ = done_tx.send(c);
        });
        let res = done_rx.recv_timeout(Duration::from_secs(2));
        let _ = rel_tx.send(());
        let _ = h4.join();
        assert_eq!(
            res.expect("remote agent error body read must stop at MAX_ERROR_BODY_BYTES"),
            1
        );
    }
}
