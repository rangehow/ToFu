//! Demand-driven out-of-band command output streaming over [`PushHub`].
//!
//! Live stdout/stderr bursts from busy commands (builds, test suites, progress
//! bars) bypass durable event persistence and thread snapshots. This hub keeps
//! a terminal-aware screen tail in memory per `(owner_id, command_key)` and
//! serializes/delivers frames over [`PushHub`] ONLY while at least one socket
//! of that owner is actively subscribed to `(COMMAND_OUTPUT_CHANNEL, command_key)`.
//!
//! Capacity policy:
//! - Live commands are never refused or evicted by hardware or concurrency caps.
//! - Each screen tail is bounded solely by the existing WebSocket frame protocol
//!   limit ([`WEBSOCKET_MAX_MESSAGE_BYTES`], reserving JSON envelope overhead).

use crate::push::hub::PushHub;
use crate::push::socket::WEBSOCKET_MAX_MESSAGE_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const COMMAND_OUTPUT_CHANNEL: &str = "command_output";
/// Maximum UTF-8 bytes kept in one command tail so a single `replace` frame
/// always fits inside the WebSocket protocol frame limit (`WEBSOCKET_MAX_MESSAGE_BYTES`).
const MAX_TAIL_BYTES: usize = WEBSOCKET_MAX_MESSAGE_BYTES / 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutputFrame {
    pub kind: CommandOutputFrameKind,
    pub text: String,
    pub truncated: bool,
    pub running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutputFrameKind {
    Append,
    Replace,
}

/// Terminal-aware rolling tail buffer that handles `\r\n` newlines and bare
/// `\r` carriage-return progress overwrites without growing unboundedly.
#[derive(Clone, Debug, Default)]
pub struct TerminalOutputScreen {
    text: String,
    truncated: bool,
    running: bool,
}

impl TerminalOutputScreen {
    pub fn new_running() -> Self {
        Self {
            text: String::new(),
            truncated: false,
            running: true,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// Apply raw terminal output. Returns `true` when the update is a pure
    /// append (no `\r` line rewrite and no head truncation occurred).
    pub fn push(&mut self, chunk: &str) -> bool {
        if chunk.is_empty() {
            return true;
        }
        let mut pure_append = true;
        let bytes = chunk.as_bytes();
        let mut i = 0;
        let mut seg_start = 0;
        while i < bytes.len() {
            if bytes[i] == b'\r' {
                if seg_start < i {
                    self.text.push_str(&chunk[seg_start..i]);
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    self.text.push('\n');
                    i += 2;
                } else {
                    // Bare CR rewinds to start of current line (progress bars).
                    pure_append = false;
                    let line_start = self.text.rfind('\n').map(|pos| pos + 1).unwrap_or(0);
                    self.text.truncate(line_start);
                    i += 1;
                }
                seg_start = i;
            } else {
                i += 1;
            }
        }
        if seg_start < bytes.len() {
            self.text.push_str(&chunk[seg_start..]);
        }
        if self.text.len() > MAX_TAIL_BYTES {
            self.trim_head_to_limit();
            self.truncated = true;
            pure_append = false;
        }
        pure_append
    }

    fn trim_head_to_limit(&mut self) {
        let excess = self.text.len().saturating_sub(MAX_TAIL_BYTES);
        let mut cut = excess;
        while cut < self.text.len() && !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        // Prefer cutting cleanly after a newline so partial ANSI sequences or
        // half-lines do not corrupt the top of the tail.
        if let Some(rel_nl) = self.text[cut..].find('\n') {
            let after_nl = cut + rel_nl + 1;
            if after_nl < self.text.len() {
                cut = after_nl;
            }
        }
        self.text.drain(..cut);
    }

    pub fn snapshot_frame(&self) -> CommandOutputFrame {
        CommandOutputFrame {
            kind: CommandOutputFrameKind::Replace,
            text: self.text.clone(),
            truncated: self.truncated,
            running: self.running,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CommandKey {
    owner_id: String,
    command_id: String,
}

#[derive(Default)]
struct HubInner {
    live: HashMap<CommandKey, TerminalOutputScreen>,
    finished: HashMap<CommandKey, TerminalOutputScreen>,
}

/// Out-of-band command output hub scoped by `(owner_id, command_id)`.
#[derive(Default)]
pub struct CommandOutputHub {
    inner: Mutex<HubInner>,
}

impl CommandOutputHub {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Record a live output chunk. Delivers a frame to `push_hub` ONLY when
    /// `owner_id` has an active subscriber on `(COMMAND_OUTPUT_CHANNEL, command_id)`.
    /// Returns the number of subscribed sockets reached (0 when collapsed).
    pub fn append(
        &self,
        owner_id: &str,
        command_id: &str,
        chunk: &str,
        push_hub: &PushHub,
    ) -> usize {
        let owner = owner_id.trim();
        let command = command_id.trim();
        if owner.is_empty() || command.is_empty() || chunk.is_empty() {
            return 0;
        }
        let key = CommandKey {
            owner_id: owner.to_string(),
            command_id: command.to_string(),
        };
        let (pure_append, replace_frame) = {
            let mut inner = self.lock();
            inner.finished.remove(&key);
            let screen = inner
                .live
                .entry(key)
                .or_insert_with(TerminalOutputScreen::new_running);
            let pure = screen.push(chunk);
            let replace = (!pure).then(|| screen.snapshot_frame());
            (pure, replace)
        };

        // Zero serialization or delivery cost when no client has the row expanded.
        if !push_hub.has_subscriber(COMMAND_OUTPUT_CHANNEL, command, owner) {
            return 0;
        }

        let (frame, latest_key) = if pure_append {
            (
                CommandOutputFrame {
                    kind: CommandOutputFrameKind::Append,
                    text: chunk.replace("\r\n", "\n"),
                    truncated: false,
                    running: true,
                },
                None,
            )
        } else {
            (
                replace_frame.expect("non-pure append yields replace frame"),
                Some("screen"),
            )
        };
        let payload = encode_frame(command, &frame);
        push_hub.deliver(COMMAND_OUTPUT_CHANNEL, command, owner, latest_key, payload)
    }

    /// Read the current screen snapshot when a client expands a live or
    /// recently settled command row.
    pub fn snapshot(&self, owner_id: &str, command_id: &str) -> Option<CommandOutputFrame> {
        let owner = owner_id.trim();
        let command = command_id.trim();
        if owner.is_empty() || command.is_empty() {
            return None;
        }
        let key = CommandKey {
            owner_id: owner.to_string(),
            command_id: command.to_string(),
        };
        let inner = self.lock();
        inner
            .live
            .get(&key)
            .or_else(|| inner.finished.get(&key))
            .map(TerminalOutputScreen::snapshot_frame)
    }

    /// Mark a command finished, emit a final `running: false` replace frame to
    /// any active subscribers, and move the screen out of the live set.
    pub fn finish(&self, owner_id: &str, command_id: &str, push_hub: &PushHub) -> usize {
        let owner = owner_id.trim();
        let command = command_id.trim();
        if owner.is_empty() || command.is_empty() {
            return 0;
        }
        let key = CommandKey {
            owner_id: owner.to_string(),
            command_id: command.to_string(),
        };
        let final_frame = {
            let mut inner = self.lock();
            let mut screen = inner
                .live
                .remove(&key)
                .unwrap_or_else(TerminalOutputScreen::new_running);
            screen.running = false;
            let frame = screen.snapshot_frame();
            inner.finished.insert(key, screen);
            frame
        };
        if !push_hub.has_subscriber(COMMAND_OUTPUT_CHANNEL, command, owner) {
            return 0;
        }
        let payload = encode_frame(command, &final_frame);
        push_hub.deliver(
            COMMAND_OUTPUT_CHANNEL,
            command,
            owner,
            Some("screen"),
            payload,
        )
    }

    /// Release retained finished tail once the durable tool result is committed
    /// or the conversation closes.
    pub fn release_finished(&self, owner_id: &str, command_id: &str) {
        let key = CommandKey {
            owner_id: owner_id.trim().to_string(),
            command_id: command_id.trim().to_string(),
        };
        self.lock().finished.remove(&key);
    }

    pub fn live_count(&self) -> usize {
        self.lock().live.len()
    }
}

fn encode_frame(command_id: &str, frame: &CommandOutputFrame) -> Arc<str> {
    Arc::from(
        json!({
            "channel": COMMAND_OUTPUT_CHANNEL,
            "taskId": command_id,
            "kind": frame.kind,
            "text": frame.text,
            "truncated": frame.truncated,
            "running": frame.running,
        })
        .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::client::{Outgoing, PushClient};

    fn drain(client: &PushClient) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| match client.try_next() {
            Some(Outgoing::Text(text)) => serde_json::from_str(&text).ok(),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn suppresses_wire_traffic_when_collapsed_and_streams_when_subscribed() {
        let push = PushHub::new();
        let output = CommandOutputHub::new();

        // Collapsed row: zero sockets reached, tail still captured for late expand.
        assert_eq!(output.append("u1", "c1:cmd1", "line 1\n", &push), 0);
        let snap = output.snapshot("u1", "c1:cmd1").unwrap();
        assert_eq!(snap.text, "line 1\n");
        assert!(snap.running);
        assert!(output.snapshot("u2", "c1:cmd1").is_none());

        // Owner u1 expands the command row and subscribes.
        let client_u1 = Arc::new(PushClient::new("u1".into(), String::new(), 64));
        let sid_u1 = push
            .register(Arc::clone(&client_u1), push.generation())
            .unwrap();
        push.subscribe(sid_u1, COMMAND_OUTPUT_CHANNEL, "c1:cmd1");

        // Owner u2 subscribed to same command_id receives nothing (owner isolation).
        let client_u2 = Arc::new(PushClient::new("u2".into(), String::new(), 64));
        let sid_u2 = push
            .register(Arc::clone(&client_u2), push.generation())
            .unwrap();
        push.subscribe(sid_u2, COMMAND_OUTPUT_CHANNEL, "c1:cmd1");

        assert_eq!(output.append("u1", "c1:cmd1", "line 2\n", &push), 1);
        assert_eq!(output.append("u1", "c1:cmd1", "10%\r50%\r100%\n", &push), 1);
        assert_eq!(output.finish("u1", "c1:cmd1", &push), 1);
        assert_eq!(output.live_count(), 0);

        let frames_u1 = drain(&client_u1);
        assert!(frames_u1
            .iter()
            .any(|f| f["kind"] == "append" && f["text"] == "line 2\n"));
        // Terminal replace frame collapses CR overwrites into clean final line.
        let last = frames_u1.last().unwrap();
        assert_eq!(last["kind"], "replace");
        assert_eq!(last["running"], false);
        assert_eq!(last["text"], "line 1\nline 2\n100%\n");

        assert!(drain(&client_u2).is_empty());
    }

    #[test]
    fn bounds_screen_tail_within_websocket_frame_limit() {
        let mut screen = TerminalOutputScreen::new_running();
        let big = format!("{}final verdict line\n", "x".repeat(MAX_TAIL_BYTES + 4096));
        let pure = screen.push(&big);
        assert!(!pure);
        assert!(screen.truncated());
        assert!(screen.text().len() <= MAX_TAIL_BYTES);
        assert!(screen.text().ends_with("final verdict line\n"));
    }
}
