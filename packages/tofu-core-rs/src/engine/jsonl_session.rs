//! Append-only JSONL tree session persistence and ATIF-v1.7 trajectory export
//! for headless `tofu run` / `tofu chat` and `/api/v4/agent/run`.
//!
//! - **JSONL tree session**: `pi`-inspired append-only log where each node
//!   points at its `parent_id`, supporting lossless resume (`--resume`),
//!   branching (`/tree`, `/clear`), model switches (`/model`), and in-place
//!   compaction summaries (`/compact`) with zero database dependency.
//! - **ATIF-v1.7 trajectory**: Harbor (`0.28.0+`) / Terminal-Bench strict Agent
//!   Trajectory Interchange Format exported directly from `SessionOutcome` +
//!   message history, with atomic rename flush on normal exit and `SIGTERM`/`SIGINT`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::cost::{estimate_raw_usage_cost_usd, extract_usage_counts};
use super::session::SessionOutcome;
use super::settlement::TerminalKind;
use super::types::{Message, ReasoningBlock, Role, ToolCall};

pub const ATIF_SCHEMA_VERSION: &str = "ATIF-v1.7";

pub fn utc_rfc3339_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    // Howard Hinnant's civil-from-days algorithm (pure std, zero deps).
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Persisted message record in a JSONL tree session (compact, provider-agnostic).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<StoredToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_meta: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_blocks: Vec<StoredReasoningBlock>,
}

fn looks_like_tool_error(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("Error") || trimmed.starts_with("[Error")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredReasoningBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_hint: Option<String>,
}

impl From<&Message> for StoredMessage {
    fn from(msg: &Message) -> Self {
        let role = match msg.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
        .to_owned();
        Self {
            role,
            content: msg.content.clone(),
            tool_calls: msg
                .tool_calls
                .iter()
                .map(|c| StoredToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                })
                .collect(),
            tool_call_id: msg.tool_call_id.clone(),
            name: None,
            is_error: msg.role == Role::Tool && looks_like_tool_error(&msg.content),
            is_meta: msg.is_meta,
            reasoning_blocks: msg
                .reasoning_blocks
                .iter()
                .map(|b| StoredReasoningBlock {
                    text: b.text.clone(),
                    signature: b.signature.clone(),
                    redacted_data: b.redacted_data.clone(),
                    provider_hint: b.provider_hint.clone(),
                })
                .collect(),
        }
    }
}

impl StoredMessage {
    pub fn to_engine_message(&self) -> Message {
        let role = match self.role.as_str() {
            "system" => Role::System,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            _ => Role::User,
        };
        let mut msg = Message::text(role, self.content.clone());
        msg.tool_calls = self
            .tool_calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments: c.arguments.clone(),
            })
            .collect();
        msg.tool_call_id = self.tool_call_id.clone();
        msg.is_meta = self.is_meta;
        msg.reasoning_blocks = self
            .reasoning_blocks
            .iter()
            .map(|b| ReasoningBlock {
                text: b.text.clone(),
                signature: b.signature.clone(),
                redacted_data: b.redacted_data.clone(),
                provider_hint: b.provider_hint.clone(),
            })
            .collect();
        msg
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
    pub model: String,
    pub profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntryKind {
    Message {
        message: StoredMessage,
    },
    ModelChange {
        model: String,
    },
    ProfileChange {
        profile: String,
    },
    Compaction {
        summary: String,
        dropped_messages: usize,
    },
    BranchReset {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_checkpoint_id: Option<String>,
    #[serde(flatten)]
    pub kind: SessionEntryKind,
}

/// Append-only tree-structured JSONL session file.
#[derive(Debug, Clone)]
pub struct JsonlTreeSession {
    path: PathBuf,
    header: SessionHeader,
    entries: Vec<SessionEntry>,
    leaf_id: Option<String>,
    next_seq: u64,
}

impl JsonlTreeSession {
    /// Default storage directory for named `--resume <ID>` sessions.
    pub fn default_sessions_dir() -> PathBuf {
        if let Ok(state_dir) = std::env::var("XDG_STATE_HOME") {
            if !state_dir.trim().is_empty() {
                return PathBuf::from(state_dir).join("tofu").join("sessions");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
        PathBuf::from(home).join(".tofu").join("sessions")
    }

    /// Resolve a `--resume` argument (either an explicit `.jsonl` path or a bare session ID).
    pub fn resolve_session_path(id_or_path: &str) -> PathBuf {
        let trimmed = id_or_path.trim();
        let candidate = PathBuf::from(trimmed);
        if candidate.extension().is_some_and(|e| e == "jsonl")
            || trimmed.contains(std::path::MAIN_SEPARATOR)
            || trimmed.contains('/')
        {
            candidate
        } else {
            let safe: String = trimmed
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            Self::default_sessions_dir().join(format!("{safe}.jsonl"))
        }
    }

    pub fn open_or_create(
        path: impl Into<PathBuf>,
        cwd: &Path,
        model: &str,
        profile: &str,
    ) -> io::Result<Self> {
        let path = path.into();
        if path.exists() && fs::metadata(&path)?.len() > 0 {
            return Self::load(path);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("sess-{}", unix_ms_now()));
        let header = SessionHeader {
            entry_type: "session".to_owned(),
            version: 1,
            id,
            timestamp: utc_rfc3339_now(),
            cwd: cwd.to_string_lossy().into_owned(),
            model: model.to_owned(),
            profile: profile.to_owned(),
        };
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)?;
        serde_json::to_writer(&mut file, &header)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(Self {
            path,
            header,
            entries: Vec::new(),
            leaf_id: None,
            next_seq: 1,
        })
    }

    pub fn load(path: PathBuf) -> io::Result<Self> {
        let file = fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut header: Option<SessionHeader> = None;
        let mut entries = Vec::new();
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if header.is_none() {
                if let Ok(h) = serde_json::from_str::<SessionHeader>(trimmed) {
                    if h.entry_type == "session" {
                        header = Some(h);
                        continue;
                    }
                }
            }
            if let Ok(entry) = serde_json::from_str::<SessionEntry>(trimmed) {
                entries.push(entry);
            }
        }
        let header = header.unwrap_or_else(|| SessionHeader {
            entry_type: "session".to_owned(),
            version: 1,
            id: path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("session")
                .to_owned(),
            timestamp: utc_rfc3339_now(),
            cwd: ".".to_owned(),
            model: String::new(),
            profile: "minimal".to_owned(),
        });
        let leaf_id = entries.last().map(|e| e.id.clone());
        let next_seq = (entries.len() as u64).saturating_add(1);
        Ok(Self {
            path,
            header,
            entries,
            leaf_id,
            next_seq,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn session_id(&self) -> &str {
        &self.header.id
    }

    pub fn model(&self) -> &str {
        &self.header.model
    }

    pub fn profile(&self) -> &str {
        &self.header.profile
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    pub fn entry(&self, id: &str) -> Option<&SessionEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Resolve the shadow-git `workspace_checkpoint_id` active at `node_id` by
    /// inspecting `node_id` first and walking up `parent_id` ancestors.
    pub fn checkpoint_for_node(&self, node_id: &str) -> Option<&str> {
        let by_id: HashMap<&str, &SessionEntry> =
            self.entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut cursor = Some(node_id);
        let mut guard = 0usize;
        while let Some(id) = cursor {
            guard += 1;
            if guard > self.entries.len().saturating_add(1) {
                break;
            }
            let entry = by_id.get(id)?;
            if let Some(cp) = entry
                .workspace_checkpoint_id
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                return Some(cp);
            }
            cursor = entry.parent_id.as_deref();
        }
        None
    }

    /// Return the checkpoint ID active at the current leaf node, if any.
    pub fn active_leaf_checkpoint(&self) -> Option<&str> {
        self.leaf_id
            .as_deref()
            .and_then(|id| self.checkpoint_for_node(id))
    }

    /// Walk up the active branch and return the newest ancestor checkpoint ID
    /// that differs from `current_cp_id` (used by `/diff` to show the latest
    /// turn's net changes when the live workspace has no newer manual edits).
    pub fn previous_distinct_checkpoint(&self, current_cp_id: &str) -> Option<&str> {
        let leaf = self.leaf_id.as_deref()?;
        let by_id: HashMap<&str, &SessionEntry> =
            self.entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut cursor = Some(leaf);
        let mut guard = 0usize;
        while let Some(id) = cursor {
            guard += 1;
            if guard > self.entries.len().saturating_add(1) {
                break;
            }
            let entry = by_id.get(id)?;
            if let Some(cp) = entry
                .workspace_checkpoint_id
                .as_deref()
                .filter(|s| !s.is_empty() && *s != current_cp_id)
            {
                return Some(cp);
            }
            cursor = entry.parent_id.as_deref();
        }
        None
    }

    fn append_entry(
        &mut self,
        parent_id: Option<String>,
        workspace_checkpoint_id: Option<String>,
        kind: SessionEntryKind,
    ) -> io::Result<String> {
        let id = format!("n{:04}", self.next_seq);
        self.next_seq = self.next_seq.saturating_add(1);
        let entry = SessionEntry {
            id: id.clone(),
            parent_id,
            timestamp: utc_rfc3339_now(),
            workspace_checkpoint_id: workspace_checkpoint_id.filter(|s| !s.trim().is_empty()),
            kind,
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        serde_json::to_writer(&mut file, &entry)?;
        file.write_all(b"\n")?;
        file.flush()?;
        self.entries.push(entry);
        self.leaf_id = Some(id.clone());
        Ok(id)
    }

    pub fn append_message(&mut self, message: &Message) -> io::Result<String> {
        self.append_message_with_checkpoint(message, None)
    }

    pub fn append_message_with_checkpoint(
        &mut self,
        message: &Message,
        workspace_checkpoint_id: Option<String>,
    ) -> io::Result<String> {
        let parent = self.leaf_id.clone();
        self.append_entry(
            parent,
            workspace_checkpoint_id,
            SessionEntryKind::Message {
                message: StoredMessage::from(message),
            },
        )
    }

    pub fn append_model_change(&mut self, model: &str) -> io::Result<String> {
        self.header.model = model.to_owned();
        let parent = self.leaf_id.clone();
        self.append_entry(
            parent,
            None,
            SessionEntryKind::ModelChange {
                model: model.to_owned(),
            },
        )
    }

    pub fn append_profile_change(&mut self, profile: &str) -> io::Result<String> {
        self.header.profile = profile.to_owned();
        let parent = self.leaf_id.clone();
        self.append_entry(
            parent,
            None,
            SessionEntryKind::ProfileChange {
                profile: profile.to_owned(),
            },
        )
    }

    pub fn append_compaction(
        &mut self,
        summary: &str,
        dropped_messages: usize,
    ) -> io::Result<String> {
        self.append_compaction_with_checkpoint(summary, dropped_messages, None)
    }

    pub fn append_compaction_with_checkpoint(
        &mut self,
        summary: &str,
        dropped_messages: usize,
        workspace_checkpoint_id: Option<String>,
    ) -> io::Result<String> {
        let parent = self.leaf_id.clone();
        self.append_entry(
            parent,
            workspace_checkpoint_id,
            SessionEntryKind::Compaction {
                summary: summary.to_owned(),
                dropped_messages,
            },
        )
    }

    /// Start a new root branch (used by `/clear` while preserving prior branches
    /// in the append-only JSONL log).
    pub fn reset_branch(&mut self, reason: &str) -> io::Result<String> {
        self.append_entry(
            None,
            None,
            SessionEntryKind::BranchReset {
                reason: reason.to_owned(),
            },
        )
    }

    /// Switch the active leaf pointer to any existing node ID in the tree.
    pub fn checkout_node(&mut self, target_id: &str) -> bool {
        if self.entries.iter().any(|e| e.id == target_id) {
            self.leaf_id = Some(target_id.to_owned());
            true
        } else {
            false
        }
    }

    /// Reconstruct active-branch messages from root (or latest Compaction/BranchReset)
    /// to the active `leaf_id`.
    pub fn active_branch_messages(&self) -> Vec<Message> {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return Vec::new();
        };
        let by_id: HashMap<&str, &SessionEntry> =
            self.entries.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut chain = Vec::new();
        let mut cursor = Some(leaf);
        let mut guard = 0usize;
        while let Some(id) = cursor {
            guard += 1;
            if guard > self.entries.len().saturating_add(1) {
                break;
            }
            let Some(entry) = by_id.get(id) else {
                break;
            };
            chain.push(*entry);
            if matches!(
                entry.kind,
                SessionEntryKind::Compaction { .. } | SessionEntryKind::BranchReset { .. }
            ) {
                break;
            }
            cursor = entry.parent_id.as_deref();
        }
        chain.reverse();
        let mut out = Vec::new();
        for entry in chain {
            match &entry.kind {
                SessionEntryKind::Message { message } => {
                    let msg = message.to_engine_message();
                    if msg.role != Role::System {
                        out.push(msg);
                    }
                }
                SessionEntryKind::Compaction { summary, .. } => {
                    let mut m = Message::text(
                        Role::User,
                        format!(
                            "<compacted_session_summary>\n{summary}\n</compacted_session_summary>"
                        ),
                    );
                    m.is_meta = true;
                    out.push(m);
                }
                SessionEntryKind::ModelChange { .. }
                | SessionEntryKind::ProfileChange { .. }
                | SessionEntryKind::BranchReset { .. } => {}
            }
        }
        out
    }

    /// Render a compact ASCII tree of all recorded session entries for `/tree`.
    pub fn render_tree(&self) -> String {
        if self.entries.is_empty() {
            return format!("Session {} (empty)", self.header.id);
        }
        let mut children: BTreeMap<Option<String>, Vec<&SessionEntry>> = BTreeMap::new();
        for e in &self.entries {
            children.entry(e.parent_id.clone()).or_default().push(e);
        }
        let mut out = format!(
            "Session {} ({}) [active leaf: {}]\n",
            self.header.id,
            self.path.display(),
            self.leaf_id.as_deref().unwrap_or("none")
        );
        fn visit(
            parent: &Option<String>,
            depth: usize,
            leaf_id: Option<&str>,
            children: &BTreeMap<Option<String>, Vec<&SessionEntry>>,
            out: &mut String,
        ) {
            let Some(nodes) = children.get(parent) else {
                return;
            };
            for node in nodes {
                let indent = "  ".repeat(depth);
                let marker = if leaf_id == Some(node.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                let label = match &node.kind {
                    SessionEntryKind::Message { message } => {
                        let snippet: String = message
                            .content
                            .replace('\n', " ")
                            .chars()
                            .take(64)
                            .collect();
                        if message.tool_calls.is_empty() {
                            format!("{}: {}", message.role, snippet)
                        } else {
                            let names: Vec<&str> =
                                message.tool_calls.iter().map(|c| c.name.as_str()).collect();
                            format!("{} [tools: {}] {}", message.role, names.join(","), snippet)
                        }
                    }
                    SessionEntryKind::ModelChange { model } => format!("[model -> {model}]"),
                    SessionEntryKind::ProfileChange { profile } => {
                        format!("[profile -> {profile}]")
                    }
                    SessionEntryKind::Compaction {
                        dropped_messages, ..
                    } => format!("[compact dropped={dropped_messages}]"),
                    SessionEntryKind::BranchReset { reason } => format!("[clear: {reason}]"),
                };
                let cp_badge = match node.workspace_checkpoint_id.as_deref() {
                    Some(cp) if !cp.is_empty() => format!(" [cp: {cp}]"),
                    _ => String::new(),
                };
                out.push_str(&format!("{marker} {indent}{} {label}{cp_badge}\n", node.id));
                visit(&Some(node.id.clone()), depth + 1, leaf_id, children, out);
            }
        }
        visit(&None, 0, self.leaf_id.as_deref(), &children, &mut out);
        out
    }
}

/// Optional metadata attached to an exported Harbor `ATIF-v1.7` trajectory.
#[derive(Debug, Clone, Default)]
pub struct AtifExportOptions<'a> {
    /// Explicit CLI/API reasoning effort (e.g. `"low"`, `"medium"`, `"off"`).
    pub reasoning_effort: Option<&'a str>,
    /// Explicit terminal exit reason (e.g. `"completed"`, `"sigterm"`, `"sigint"`, `"error"`).
    pub exit_reason: Option<&'a str>,
    /// Whether execution was interrupted before normal completion (e.g. `SIGTERM`/`SIGINT`).
    pub interrupted: bool,
    /// Optional explicit ATIF-v1.7 `trajectory_id` (defaults to `session_id`).
    pub trajectory_id: Option<&'a str>,
    /// Optional human-readable trajectory notes.
    pub notes: Option<&'a str>,
}

/// Export a strict Harbor `ATIF-v1.7` trajectory JSON document from a
/// `SessionOutcome` and conversation messages (default options).
pub fn export_atif_trajectory(
    session_id: &str,
    model_name: &str,
    profile: &str,
    cwd: Option<&Path>,
    outcome: &SessionOutcome,
) -> Value {
    export_atif_trajectory_with_options(
        session_id,
        model_name,
        profile,
        cwd,
        outcome,
        &AtifExportOptions::default(),
    )
}

/// Export a strict Harbor `0.28.0+` `ATIF-v1.7` trajectory JSON document
/// (conforming to Pydantic `extra = "forbid"` on every model) from a
/// `SessionOutcome` — including partial trajectories flushed on `SIGTERM`/`SIGINT`.
pub fn export_atif_trajectory_with_options(
    session_id: &str,
    model_name: &str,
    profile: &str,
    cwd: Option<&Path>,
    outcome: &SessionOutcome,
    opts: &AtifExportOptions<'_>,
) -> Value {
    let mut steps: Vec<Value> = Vec::new();
    let mut step_id: u64 = 1;
    let now_ts = utc_rfc3339_now();

    let interrupted = opts.interrupted
        || matches!(outcome.kind, TerminalKind::Aborted)
        || outcome.finish_reason.as_deref() == Some("aborted");
    let errored = !interrupted
        && (matches!(outcome.kind, TerminalKind::Error)
            || outcome.error_kind.is_some()
            || outcome.finish_reason.as_deref() == Some("error"));
    let terminal_kind_str = if interrupted {
        "aborted"
    } else if errored {
        "error"
    } else {
        "done"
    };
    let exit_reason = opts.exit_reason.unwrap_or(if interrupted {
        outcome.finish_reason.as_deref().unwrap_or("aborted")
    } else if errored {
        outcome
            .error_kind
            .as_deref()
            .or(outcome.finish_reason.as_deref())
            .unwrap_or("error")
    } else {
        "completed"
    });

    // Index tool results by `tool_call_id` so each assistant tool-calling step
    // pairs cleanly with its `observation.results[]`.
    let mut tool_outputs: HashMap<&str, (&str, bool)> = HashMap::new();
    for msg in &outcome.messages {
        if msg.role == Role::Tool {
            if let Some(cid) = msg.tool_call_id.as_deref() {
                tool_outputs.insert(
                    cid,
                    (msg.content.as_str(), looks_like_tool_error(&msg.content)),
                );
            }
        }
    }

    let mut usage_idx = 0usize;
    for msg in &outcome.messages {
        match msg.role {
            Role::System => {
                steps.push(json!({
                    "step_id": step_id,
                    "timestamp": now_ts,
                    "source": "system",
                    "message": msg.content,
                }));
                step_id += 1;
            }
            Role::User => {
                steps.push(json!({
                    "step_id": step_id,
                    "timestamp": now_ts,
                    "source": if msg.is_meta { "system" } else { "user" },
                    "message": msg.content,
                }));
                step_id += 1;
            }
            Role::Assistant => {
                let mut step = Map::new();
                step.insert("step_id".into(), json!(step_id));
                step.insert("timestamp".into(), json!(now_ts));
                step.insert("source".into(), json!("agent"));
                step.insert("model_name".into(), json!(model_name));
                step.insert("llm_call_count".into(), json!(1));
                if let Some(eff) = opts.reasoning_effort {
                    step.insert("reasoning_effort".into(), json!(eff));
                }
                step.insert("message".into(), json!(msg.content));
                let reasoning: String = msg
                    .reasoning_blocks
                    .iter()
                    .filter_map(|b| b.text.as_deref())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !reasoning.is_empty() {
                    step.insert("reasoning_content".into(), json!(reasoning));
                }
                if !msg.tool_calls.is_empty() {
                    let mut calls_json = Vec::with_capacity(msg.tool_calls.len());
                    let mut obs_results = Vec::with_capacity(msg.tool_calls.len());
                    for tc in &msg.tool_calls {
                        let parsed_args: Value = serde_json::from_str(&tc.arguments)
                            .unwrap_or_else(|_| json!({ "raw": tc.arguments }));
                        calls_json.push(json!({
                            "tool_call_id": tc.id,
                            "function_name": tc.name,
                            "arguments": parsed_args,
                        }));
                        if let Some((out_text, is_err)) = tool_outputs.get(tc.id.as_str()) {
                            // Harbor ATIF-v1.7 `ObservationResult` has `extra="forbid"` and
                            // only permits `{source_call_id, content, subagent_trajectory_ref, extra}`.
                            obs_results.push(json!({
                                "source_call_id": tc.id,
                                "content": out_text,
                                "extra": { "is_error": is_err },
                            }));
                        }
                    }
                    step.insert("tool_calls".into(), Value::Array(calls_json));
                    if !obs_results.is_empty() {
                        step.insert("observation".into(), json!({ "results": obs_results }));
                    }
                }
                if let Some(round_usage) = outcome.usage_rounds.get(usage_idx) {
                    let counts = extract_usage_counts(round_usage);
                    let round_cost = estimate_raw_usage_cost_usd(model_name, round_usage);
                    let mut metrics = Map::new();
                    if counts.input_tokens > 0 {
                        metrics.insert("prompt_tokens".into(), json!(counts.input_tokens));
                    }
                    if counts.output_tokens > 0 {
                        metrics.insert("completion_tokens".into(), json!(counts.output_tokens));
                    }
                    if counts.cache_read_tokens > 0 {
                        metrics.insert("cached_tokens".into(), json!(counts.cache_read_tokens));
                    }
                    if round_cost > 0.0 {
                        metrics.insert("cost_usd".into(), json!(round_cost));
                    }
                    let mut metrics_extra = Map::new();
                    if counts.thinking_tokens > 0 {
                        metrics_extra
                            .insert("reasoning_tokens".into(), json!(counts.thinking_tokens));
                    }
                    if counts.cache_write_tokens > 0 {
                        metrics_extra.insert(
                            "cache_creation_tokens".into(),
                            json!(counts.cache_write_tokens),
                        );
                    }
                    if !metrics_extra.is_empty() {
                        metrics.insert("extra".into(), Value::Object(metrics_extra));
                    }
                    if !metrics.is_empty() {
                        step.insert("metrics".into(), Value::Object(metrics));
                    }
                    usage_idx += 1;
                }
                steps.push(Value::Object(step));
                step_id += 1;
            }
            Role::Tool => {
                // Paired into the preceding assistant step's `observation.results`.
            }
        }
    }

    // Harbor ATIF-v1.7 enforces `steps` with `min_length=1`.
    if steps.is_empty() {
        steps.push(json!({
            "step_id": 1,
            "timestamp": now_ts,
            "source": "system",
            "message": format!("Session ended before recording steps ({exit_reason})."),
        }));
    }

    let totals = &outcome.usage_totals;
    let mut agent_extra = Map::new();
    agent_extra.insert("profile".into(), json!(profile));
    if let Some(dir) = cwd {
        agent_extra.insert("cwd".into(), json!(dir.to_string_lossy()));
    }
    if let Some(eff) = opts.reasoning_effort {
        agent_extra.insert("reasoning_effort".into(), json!(eff));
    }

    let mut final_metrics_extra = Map::new();
    if totals.estimated {
        final_metrics_extra.insert("estimated".into(), Value::Bool(true));
    }
    final_metrics_extra.insert(
        "total_reasoning_tokens".into(),
        json!(totals.thinking_tokens),
    );
    final_metrics_extra.insert(
        "total_cache_creation_tokens".into(),
        json!(totals.cache_write_tokens),
    );
    final_metrics_extra.insert("rounds".into(), json!(outcome.request_count));
    final_metrics_extra.insert("exit_reason".into(), json!(exit_reason));
    final_metrics_extra.insert("terminal_kind".into(), json!(terminal_kind_str));

    let mut root_extra = Map::new();
    root_extra.insert("exit_reason".into(), json!(exit_reason));
    root_extra.insert(
        "finish_reason".into(),
        json!(outcome.finish_reason.as_deref().unwrap_or(exit_reason)),
    );
    root_extra.insert("terminal_kind".into(), json!(terminal_kind_str));
    root_extra.insert("interrupted".into(), json!(interrupted));
    if let Some(err_kind) = outcome.error_kind.as_deref() {
        root_extra.insert("error_kind".into(), json!(err_kind));
    }
    if let Some(err_detail) = outcome.error_detail.as_deref() {
        root_extra.insert("error_detail".into(), json!(err_detail));
    }

    let trajectory_id = opts
        .trajectory_id
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id);

    let mut root = Map::new();
    root.insert("schema_version".into(), json!(ATIF_SCHEMA_VERSION));
    root.insert("session_id".into(), json!(session_id));
    root.insert("trajectory_id".into(), json!(trajectory_id));
    root.insert(
        "agent".into(),
        json!({
            "name": "tofu",
            "version": env!("CARGO_PKG_VERSION"),
            "model_name": model_name,
            "extra": Value::Object(agent_extra),
        }),
    );
    root.insert("steps".into(), Value::Array(steps.clone()));
    if let Some(notes) = opts.notes.filter(|s| !s.is_empty()) {
        root.insert("notes".into(), json!(notes));
    } else if interrupted {
        root.insert(
            "notes".into(),
            json!(format!(
                "Interrupted ({exit_reason}); atomically flushed {} step(s).",
                steps.len()
            )),
        );
    }
    root.insert(
        "final_metrics".into(),
        json!({
            "total_prompt_tokens": totals.input_tokens,
            "total_completion_tokens": totals.output_tokens,
            "total_cached_tokens": totals.cache_read_tokens,
            "total_cost_usd": totals.estimated_cost_usd,
            "total_steps": steps.len(),
            "extra": Value::Object(final_metrics_extra),
        }),
    );
    root.insert("extra".into(), Value::Object(root_extra));
    Value::Object(root)
}

/// Atomically persist an ATIF-v1.7 trajectory JSON document to `path` via
/// sibling temporary file + `sync_all()` + POSIX `rename` so external Harbor /
/// benchmark harnesses never observe a truncated JSON file even under `SIGTERM`.
pub fn write_atif_atomic(path: &Path, atif: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let serialized = serde_json::to_string_pretty(atif)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("trajectory.atif.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(serialized.as_bytes())?;
        f.write_all(b"\n")?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Build the trajectory field for `/api/v4/agent/run` (`"none"`, `"summary"`,
/// `"full"`, or `"atif"`), always populated from real execution steps (never a
/// synthetic 1-step stub).
pub fn build_trajectory_payload(
    mode: &str,
    session_id: &str,
    model_name: &str,
    profile: &str,
    cwd: Option<&Path>,
    outcome: &SessionOutcome,
) -> Option<Value> {
    match mode {
        "none" | "" => None,
        "atif" => Some(export_atif_trajectory(
            session_id, model_name, profile, cwd, outcome,
        )),
        "summary" => {
            let mut steps = Vec::new();
            let mut round = 0u32;
            for msg in &outcome.messages {
                if msg.role == Role::Assistant {
                    round += 1;
                    let tool_names: Vec<&str> =
                        msg.tool_calls.iter().map(|c| c.name.as_str()).collect();
                    steps.push(json!({
                        "round": round,
                        "role": "assistant",
                        "content_chars": msg.content.len(),
                        "tool_calls": tool_names,
                    }));
                }
            }
            Some(json!({
                "mode": "summary",
                "rounds": round,
                "steps": steps,
                "usage_totals": {
                    "prompt_tokens": outcome.usage_totals.input_tokens,
                    "completion_tokens": outcome.usage_totals.output_tokens,
                    "cache_read_tokens": outcome.usage_totals.cache_read_tokens,
                    "cost_usd": outcome.usage_totals.estimated_cost_usd,
                }
            }))
        }
        "full" => {
            let serialized_messages: Vec<StoredMessage> =
                outcome.messages.iter().map(StoredMessage::from).collect();
            Some(json!({
                "mode": "full",
                "rounds": outcome.request_count,
                "messages": serialized_messages,
                "usage_rounds": outcome.usage_rounds,
                "usage_totals": {
                    "prompt_tokens": outcome.usage_totals.input_tokens,
                    "completion_tokens": outcome.usage_totals.output_tokens,
                    "cache_read_tokens": outcome.usage_totals.cache_read_tokens,
                    "cost_usd": outcome.usage_totals.estimated_cost_usd,
                }
            }))
        }
        _ => None,
    }
}
