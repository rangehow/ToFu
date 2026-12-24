//! The desktop bridge state authority.
//!
//! One [`DesktopEngine`] owns every piece of mutable bridge state: the last
//! poll timestamp, registered agents and their liveness, queued commands and
//! claims, and command output streams. Pure ordering/admission decisions are
//! delegated to `tofu-runtime-ops` desktop bridge operations; this module only
//! applies their plans to owned state and passes caller-provided wall-clock
//! timestamps so tests can advance time deterministically.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Map, Value};

use tofu_runtime_ops::desktop::bridge::dispatch as bridge_op;

use crate::desktop_domain::config;
use crate::desktop_domain::error::{DesktopError, DesktopResult};

#[derive(Debug, Clone)]
pub struct Command {
    pub id: String,
    pub cmd_type: String,
    pub params: Value,
    pub user_id: String,
    pub created_at: f64,
    pub target_agent_id: Option<String>,
    pub claimed_agent_id: Option<String>,
    pub ttl: Option<f64>,
    pub stream_limits: Option<Value>,
    pub fire_and_forget: bool,
    pub caller_detached: bool,
    pub delivery_acknowledged: bool,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub stream_error: Option<String>,
    pub replay_expires_at: Option<f64>,
    pub device_lost: bool,
    pub settled: bool,
}

impl Command {
    fn meta_snapshot(&self, include_params: bool) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), Value::String(self.id.clone()));
        out.insert("type".into(), Value::String(self.cmd_type.clone()));
        out.insert("user_id".into(), Value::String(self.user_id.clone()));
        out.insert(
            "claimed_agent_id".into(),
            self.claimed_agent_id
                .clone()
                .map_or(Value::Null, Value::String),
        );
        out.insert(
            "target_agent_id".into(),
            self.target_agent_id
                .clone()
                .map_or(Value::Null, Value::String),
        );
        out.insert("created_at".into(), json!(self.created_at));
        out.insert("ttl".into(), json!(self.ttl));
        out.insert("event_set".into(), Value::Bool(self.settled));
        out.insert(
            "stream_limits".into(),
            self.stream_limits.clone().unwrap_or(Value::Null),
        );
        out.insert(
            "stream_error".into(),
            self.stream_error.clone().map_or(Value::Null, Value::String),
        );
        out.insert("fire_and_forget".into(), Value::Bool(self.fire_and_forget));
        out.insert("caller_detached".into(), Value::Bool(self.caller_detached));
        out.insert(
            "delivery_acknowledged".into(),
            Value::Bool(self.delivery_acknowledged),
        );
        out.insert("replay_expires_at".into(), json!(self.replay_expires_at));
        if include_params {
            out.insert("params".into(), self.params.clone());
        }
        Value::Object(out)
    }

    fn full_snapshot(&self, include_params: bool) -> Value {
        let mut out = self
            .meta_snapshot(include_params)
            .as_object()
            .cloned()
            .unwrap_or_default();
        out.insert("result".into(), self.result.clone().unwrap_or(Value::Null));
        out.insert(
            "error".into(),
            self.error.clone().map_or(Value::Null, Value::String),
        );
        out.insert("device_lost".into(), Value::Bool(self.device_lost));
        out.insert("settled".into(), Value::Bool(self.settled));
        Value::Object(out)
    }
}

#[derive(Debug, Clone)]
struct StreamRecord {
    owner_scope: String,
    chunks: BTreeMap<i64, (String, String)>,
    done: bool,
    done_seq: Option<i64>,
    updated_at: f64,
    consumed_seq: i64,
    bytes: usize,
}

impl StreamRecord {
    fn new(updated_at: f64, owner_scope: &str) -> Self {
        Self {
            owner_scope: owner_scope.to_owned(),
            chunks: BTreeMap::new(),
            done: false,
            done_seq: None,
            updated_at,
            consumed_seq: 0,
            bytes: 0,
        }
    }

    fn snapshot(&self) -> Value {
        let chunks: Map<String, Value> = self
            .chunks
            .iter()
            .map(|(seq, (kind, data))| (seq.to_string(), json!([kind.clone(), data.clone()])))
            .collect();
        json!({
            "updated_at": self.updated_at,
            "consumed_seq": self.consumed_seq,
            "bytes": self.bytes,
            "done": self.done,
            "done_seq": self.done_seq,
            "chunks": Value::Object(chunks),
        })
    }
}

#[derive(Default)]
struct Inner {
    last_poll: f64,
    agents: BTreeMap<String, Value>,
    commands: BTreeMap<String, Command>,
    // Reserved invocation IDs awaiting authorization. A revocation marks
    // an in-flight check invalid until its caller drops the reservation.
    desktop_checks: BTreeMap<String, bool>,
    streams: BTreeMap<String, StreamRecord>,
}

pub struct AgentRegistration<'a> {
    pub agent_id: &'a str,
    pub meta: &'a Map<String, Value>,
    pub user_id: &'a str,
    pub key_id: &'a str,
    pub now: f64,
    pub merged_manifest: Value,
    pub resync_required: bool,
}

pub struct NewCommand {
    pub cmd_type: String,
    pub params: Value,
    pub target_agent_id: Option<String>,
    pub user_id: String,
    pub cmd_id: String,
    pub ttl: Option<f64>,
    pub stream_limits: Option<Value>,
    pub fire_and_forget: bool,
    pub now: f64,
}

/// The pickup state of a targeted, pending command. A withdrawal and
/// the desktop poll's claim use the same queue lock.
#[derive(Debug, PartialEq)]
pub enum PendingPickup {
    WaitUntil(f64),
    Withdrawn,
    ObserveCompletion,
}

pub struct DesktopEngine {
    inner: Mutex<Inner>,
}

#[cfg(any(test, target_os = "linux"))]
pub(crate) struct DesktopCheck<'a> {
    engine: &'a DesktopEngine,
    id: String,
}

#[cfg(any(test, target_os = "linux"))]
impl Drop for DesktopCheck<'_> {
    fn drop(&mut self) {
        self.engine.lock().desktop_checks.remove(&self.id);
    }
}

impl Default for DesktopEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopEngine {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ── Time and presence ────────────────────────────────────────────────

    pub fn last_poll_time(&self) -> f64 {
        self.lock().last_poll
    }

    pub fn record_poll(&self, now: f64) {
        self.lock().last_poll = now;
    }

    pub fn is_connected(&self, now: f64) -> bool {
        now - self.lock().last_poll < config::connected_window_s()
    }

    // ── Agent registry ───────────────────────────────────────────────────

    pub fn register_agent(&self, registration: AgentRegistration<'_>) -> DesktopResult<Value> {
        let AgentRegistration {
            agent_id,
            meta,
            user_id,
            key_id,
            now,
            merged_manifest,
            resync_required,
        } = registration;
        let mut inner = self.lock();
        let prev = inner
            .agents
            .get(agent_id)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut prev_without_active = prev.clone();
        prev_without_active.remove("active_command_ids");
        let merged = bridge_op(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": agent_id,
                "meta": Value::Object(meta.clone()),
                "prev": Value::Object(prev_without_active),
                "user_id": user_id,
                "key_id": key_id,
                "now": now,
                "connected_window_s": config::connected_window_s(),
                "merged_manifest": merged_manifest,
                "resync_required": resync_required,
            }),
        )?;
        let mut record = merged
            .get("record")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(node) = meta.get("agent_id").and_then(Value::as_str) {
            record.insert("wire_agent_id".into(), json!(node));
        }
        let active_ids = merged
            .get("active_command_ids")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        record.insert(
            "active_command_ids".into(),
            Value::Array(active_ids.clone()),
        );
        for active in &active_ids {
            let Some(command_id) = active.as_str() else {
                continue;
            };
            if let Some(command) = inner.commands.get_mut(command_id) {
                if command.user_id == user_id
                    && command.claimed_agent_id.as_deref() == Some(agent_id)
                {
                    command.delivery_acknowledged = true;
                }
            }
        }
        inner
            .agents
            .insert(agent_id.to_string(), Value::Object(record));
        inner.last_poll = now;
        Ok(merged.get("connection").cloned().unwrap_or(Value::Null))
    }

    pub fn agent_snapshot(&self, agent_id: &str) -> Value {
        self.lock()
            .agents
            .get(agent_id)
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub fn clear_agents(&self) {
        self.lock().agents.clear();
    }

    pub fn agent_needs_manifest_resync(&self, agent_id: &str, user_id: &str) -> bool {
        let inner = self.lock();
        let Some(agent) = inner.agents.get(agent_id) else {
            return false;
        };
        if !user_id.is_empty() && agent.get("user_id").and_then(Value::as_str) != Some(user_id) {
            return false;
        }
        agent
            .get("manifest_resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn agent_public(agent: &Value) -> Value {
        let Some(obj) = agent.as_object() else {
            return Value::Object(Map::new());
        };
        const HIDDEN: &[&str] = &[
            "active_command_ids",
            "execution_slots",
            "protocol_version",
            "connection_epoch",
            "connected_at",
            "lost_epoch",
            "wire_agent_id",
        ];
        Value::Object(
            obj.iter()
                .filter(|(key, _)| !HIDDEN.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )
    }

    pub fn online_agents(&self, now: f64) -> Vec<Value> {
        let window = config::connected_window_s();
        let inner = self.lock();
        inner
            .agents
            .values()
            .filter(|agent| {
                now - agent
                    .get("last_seen")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    < window
            })
            .map(Self::agent_public)
            .collect()
    }

    pub fn list_agents_with_wire_id(
        &self,
        now: f64,
        user_id: Option<&str>,
    ) -> Vec<(Option<String>, Value)> {
        let window = config::connected_window_s();
        let inner = self.lock();
        inner
            .agents
            .values()
            .filter(|agent| match user_id {
                None => true,
                Some(user) => agent.get("user_id").and_then(Value::as_str).unwrap_or("") == user,
            })
            .map(|agent| {
                let wire_id = agent
                    .get("wire_agent_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let mut public = Self::agent_public(agent);
                if let Some(obj) = public.as_object_mut() {
                    let last_seen = agent
                        .get("last_seen")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let online = now - last_seen < window;
                    obj.insert("online".into(), Value::Bool(online));
                    let running = if online {
                        agent
                            .get("active_command_ids")
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len)
                    } else {
                        0
                    };
                    obj.insert("running".into(), json!(running));
                }
                (wire_id, public)
            })
            .collect()
    }

    pub fn list_agents(&self, now: f64, user_id: Option<&str>) -> Vec<Value> {
        self.list_agents_with_wire_id(now, user_id)
            .into_iter()
            .map(|(_, public)| public)
            .collect()
    }

    pub fn online_connection(&self, agent_id: &str, user_id: &str, now: f64) -> Value {
        let window = config::connected_window_s();
        let inner = self.lock();
        let Some(agent) = inner.agents.get(agent_id) else {
            return Value::Null;
        };
        if !Self::connection_expiry(agent, user_id, window).is_some_and(|expiry| now < expiry) {
            return Value::Null;
        }
        json!({
            "agent_id": agent_id,
            "user_id": agent.get("user_id").cloned().unwrap_or(Value::String(String::new())),
            "name": agent.get("name").cloned().unwrap_or(Value::String(String::new())),
            "connection_epoch": agent.get("connection_epoch").cloned().unwrap_or(Value::Null),
            "connected_at": agent.get("connected_at").cloned().unwrap_or(Value::Null),
        })
    }

    fn connection_expiry(agent: &Value, user_id: &str, window: f64) -> Option<f64> {
        (agent["user_id"].as_str() == Some(user_id))
            .then(|| agent["last_seen"].as_f64().unwrap_or(0.0) + window)
    }

    fn agents_liveness_snapshot(inner: &Inner) -> Value {
        let mut out = Map::new();
        for (agent_id, agent) in &inner.agents {
            out.insert(
                agent_id.clone(),
                json!({
                    "user_id": agent.get("user_id").cloned().unwrap_or(Value::String(String::new())),
                    "last_seen": agent.get("last_seen").cloned().unwrap_or(json!(0)),
                    "active_command_ids": agent
                        .get("active_command_ids")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                    "protocol_version": agent.get("protocol_version").cloned().unwrap_or(Value::Null),
                    "name": agent.get("name").cloned().unwrap_or(Value::String(String::new())),
                    "key_id": agent.get("key_id").cloned().unwrap_or(Value::String(String::new())),
                    "connection_epoch": agent.get("connection_epoch").cloned().unwrap_or(Value::Null),
                    "lost_epoch": agent.get("lost_epoch").cloned().unwrap_or(Value::Null),
                }),
            );
        }
        Value::Object(out)
    }

    fn command_active(inner: &Inner, command: &Command, now: f64) -> bool {
        let Some(agent_id) = command.claimed_agent_id.as_deref() else {
            return false;
        };
        let Some(agent) = inner.agents.get(agent_id) else {
            return false;
        };
        if agent.get("user_id").and_then(Value::as_str) != Some(command.user_id.as_str()) {
            return false;
        }
        let last_seen = agent
            .get("last_seen")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if now - last_seen >= config::connected_window_s() {
            return false;
        }
        agent
            .get("active_command_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| {
                ids.iter()
                    .any(|id| id.as_str() == Some(command.id.as_str()))
            })
    }

    pub fn command_active_by_id(&self, cmd_id: &str, now: f64) -> bool {
        let inner = self.lock();
        inner
            .commands
            .get(cmd_id)
            .is_some_and(|command| Self::command_active(&inner, command, now))
    }

    // ── Commands ─────────────────────────────────────────────────────────

    pub fn command_snapshot(&self, cmd_id: &str, include_params: bool) -> Value {
        self.lock()
            .commands
            .get(cmd_id)
            .map(|command| command.full_snapshot(include_params))
            .unwrap_or(Value::Null)
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn reserve_desktop_step(&self, id: &str) -> Option<DesktopCheck<'_>> {
        let mut inner = self.lock();
        if inner.desktop_checks.contains_key(id) || inner.commands.contains_key(id) {
            return None;
        }
        inner.desktop_checks.insert(id.to_owned(), true);
        Some(DesktopCheck {
            engine: self,
            id: id.to_owned(),
        })
    }

    pub fn enqueue_command(&self, new: NewCommand) -> DesktopResult<Value> {
        let NewCommand {
            cmd_type,
            params,
            target_agent_id,
            user_id,
            cmd_id,
            ttl,
            stream_limits,
            fire_and_forget,
            now,
        } = new;
        if let Some(limits) = stream_limits.as_ref() {
            let validation = bridge_op(
                "desktop_bridge_validate_stream_limits",
                &json!({ "stream_limits": limits }),
            )?;
            if let Some(error) = validation.as_str() {
                return Err(DesktopError::value(error));
            }
        }
        let command = Command {
            id: cmd_id.clone(),
            cmd_type,
            params: if params.is_null() {
                Value::Object(Map::new())
            } else {
                params
            },
            user_id,
            created_at: now,
            target_agent_id,
            claimed_agent_id: None,
            ttl: ttl.filter(|value| *value != 0.0),
            stream_limits,
            fire_and_forget,
            caller_detached: false,
            delivery_acknowledged: false,
            result: None,
            error: None,
            stream_error: None,
            replay_expires_at: None,
            device_lost: false,
            settled: false,
        };
        let mut inner = self.lock();
        if inner.commands.contains_key(&cmd_id) {
            return Err(DesktopError::value("Command ID is already in flight"));
        }
        if command.cmd_type == "desktop_step" && inner.desktop_checks.get(&cmd_id) != Some(&true) {
            return Err(DesktopError::value("Desktop control was not authorized"));
        }
        if inner
            .streams
            .get(&cmd_id)
            .is_some_and(|entry| entry.owner_scope != command.user_id)
        {
            inner.streams.remove(&cmd_id);
        }
        inner.commands.insert(cmd_id.clone(), command);
        Ok(Value::String(cmd_id))
    }

    pub fn attach_existing(
        &self,
        cmd_id: &str,
        cmd_type: &str,
        target_agent_id: Option<&str>,
        user_id: &str,
    ) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let Some(command) = inner.commands.get(cmd_id) else {
            return Ok(json!({ "ok": false, "missing": true }));
        };
        let check = bridge_op(
            "desktop_bridge_attach_existing_check",
            &json!({
                "cmd": command.meta_snapshot(false),
                "cmd_type": cmd_type,
                "target_agent_id": target_agent_id,
                "user_id": user_id,
            }),
        )?;
        if check.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(json!({
                "ok": false,
                "missing": false,
                "error": check.get("error").cloned().unwrap_or(Value::Null),
            }));
        }
        let command = inner.commands.get_mut(cmd_id).expect("checked above");
        command.caller_detached = false;
        Ok(json!({
            "ok": true,
            "missing": false,
            "command": command.full_snapshot(true),
        }))
    }

    pub fn detach_command(&self, cmd_id: &str) -> bool {
        let mut inner = self.lock();
        if let Some(command) = inner.commands.get_mut(cmd_id) {
            command.caller_detached = true;
            true
        } else {
            false
        }
    }

    pub fn retire_command(&self, cmd_id: &str) -> Value {
        let mut inner = self.lock();
        let snapshot = inner
            .commands
            .get(cmd_id)
            .map(|command| command.full_snapshot(true))
            .unwrap_or(Value::Null);
        inner.commands.remove(cmd_id);
        snapshot
    }

    /// Check the target's current liveness and withdraw an unclaimed command
    /// under the same lock used to deliver it in a desktop poll.
    pub fn pending_pickup(&self, cmd_id: &str, now: f64, deadline_elapsed: bool) -> PendingPickup {
        let mut inner = self.lock();
        let Some(command) = inner.commands.get(cmd_id) else {
            return PendingPickup::ObserveCompletion;
        };
        if command.settled || command.claimed_agent_id.is_some() {
            return PendingPickup::ObserveCompletion;
        }
        let Some(target) = command.target_agent_id.as_deref() else {
            return PendingPickup::ObserveCompletion;
        };
        let expiry = inner.agents.get(target).and_then(|agent| {
            Self::connection_expiry(agent, &command.user_id, config::connected_window_s())
        });
        if !deadline_elapsed {
            if let Some(expiry) = expiry.filter(|expiry| now < *expiry) {
                return PendingPickup::WaitUntil(expiry);
            }
        }
        inner.commands.remove(cmd_id);
        inner.streams.remove(cmd_id);
        PendingPickup::Withdrawn
    }

    pub fn pending_commands_count(&self) -> usize {
        self.lock()
            .commands
            .values()
            .filter(|command| !command.settled)
            .count()
    }

    /// Revoke under the same lock as pickup. A claimed command cannot be
    /// rolled back, but it must not be reissued or return pixels on revocation.
    pub(crate) fn withdraw_desktop_steps(&self, owner_scope: &str, prefix: &str) -> bool {
        let mut withdrawn = false;
        let mut inner = self.lock();
        // The prefix binds both the conversation and its authenticated owner.
        for (id, valid) in &mut inner.desktop_checks {
            if id.starts_with(prefix) {
                *valid = false;
            }
        }
        for command in inner.commands.values_mut() {
            if command.cmd_type == "desktop_step"
                && command.user_id == owner_scope
                && command.id.starts_with(prefix)
                && !command.settled
            {
                command.error = Some("Desktop control revoked".into());
                command.settled = true;
                withdrawn = true;
            }
        }
        withdrawn
    }

    pub fn pending_commands_for_agents(&self, user_id: &str, agents: &HashSet<String>) -> usize {
        self.lock()
            .commands
            .values()
            .filter(|command| {
                !command.settled
                    && command.user_id == user_id
                    && command
                        .target_agent_id
                        .as_ref()
                        .or(command.claimed_agent_id.as_ref())
                        .is_some_and(|agent| agents.contains(agent))
            })
            .count()
    }

    pub fn take_pending_commands(
        &self,
        agent_id: &str,
        user_id: &str,
        home_tiers: Value,
        now: f64,
    ) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let commands: Vec<Value> = inner
            .commands
            .values()
            .map(|command| command.meta_snapshot(true))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_take_pending_plan",
            &json!({
                "agent_id": agent_id,
                "user_id": user_id,
                "home_tiers": home_tiers,
                "now": now,
                "connected_window_s": config::connected_window_s(),
                "command_ttl_s": config::command_ttl_s(),
                "command_batch_limit": config::command_batch_limit(),
                "protocol_version": config::protocol_version(),
                "agents": Self::agents_liveness_snapshot(&inner),
                "commands": commands,
            }),
        )?;

        for item in plan
            .get("expired")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(command) = inner.commands.get_mut(id) {
                if !command.settled {
                    command.error = Some("Command expired (stale cleanup)".into());
                    command.settled = true;
                }
            }
            if item.get("pop").and_then(Value::as_bool).unwrap_or(false) {
                inner.commands.remove(id);
            }
        }

        for item in plan
            .get("withdrawn")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(command) = inner.commands.get_mut(id) {
                if !command.settled {
                    command.error = item
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    command.settled = true;
                }
            }
            if item.get("pop").and_then(Value::as_bool).unwrap_or(false) {
                inner.commands.remove(id);
            }
        }

        for item in plan
            .get("claimed")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(command) = inner.commands.get_mut(id) {
                command.claimed_agent_id = Some(agent_id.to_string());
                if command.replay_expires_at.is_none() {
                    command.replay_expires_at =
                        item.get("replay_expires_at").and_then(Value::as_f64);
                }
            }
            if item
                .get("pop_fire_and_forget")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                inner.commands.remove(id);
            }
        }

        Ok(plan
            .get("pending")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())))
    }

    pub fn consume_command(
        &self,
        cmd_id: &str,
        target_agent_id: &str,
        user_id: &str,
    ) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let Some(command) = inner.commands.get(cmd_id) else {
            return Ok(Value::Null);
        };
        if command.target_agent_id.as_deref() != Some(target_agent_id)
            || command.user_id != user_id
            || !truthy(command.stream_limits.as_ref())
        {
            return Ok(Value::Null);
        }
        let stream_payload = inner
            .streams
            .get(cmd_id)
            .map(StreamRecord::snapshot)
            .unwrap_or(Value::Null);
        let result = bridge_op(
            "desktop_bridge_consume_command",
            &json!({ "stream": stream_payload }),
        )?;
        if let Some(stream) = inner.streams.get_mut(cmd_id) {
            for seq in result
                .get("popped_seqs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Some(seq) = seq.as_i64() {
                    stream.chunks.remove(&seq);
                }
            }
            stream.bytes = result.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
            stream.consumed_seq = result
                .get("consumed_seq")
                .and_then(Value::as_i64)
                .unwrap_or(stream.consumed_seq);
        }
        let command = inner.commands.get(cmd_id).expect("checked above");
        Ok(json!({
            "frames": result.get("frames").cloned().unwrap_or_else(|| json!([])),
            "stream_done": result.get("stream_done").cloned().unwrap_or(Value::Bool(false)),
            "settled": command.settled,
            "result": command.result.clone().unwrap_or(Value::Null),
            "error": command.stream_error.clone().or_else(|| command.error.clone()),
        }))
    }

    pub fn release_command(&self, cmd_id: &str, target_agent_id: &str, user_id: &str) -> bool {
        let mut inner = self.lock();
        let Some(command) = inner.commands.get(cmd_id) else {
            return false;
        };
        if command.target_agent_id.as_deref() != Some(target_agent_id) || command.user_id != user_id
        {
            return false;
        }
        let claimed = command.claimed_agent_id.is_some();
        inner.commands.remove(cmd_id);
        inner.streams.remove(cmd_id);
        claimed
    }

    pub fn resolve_results(&self, results: &[Value], agent_id: &str, user_id: &str) -> Value {
        let mut inner = self.lock();
        let mut resolved = Vec::new();
        let mut rejected = Vec::new();
        for row in results {
            let Some(cmd_id) = row.get("id").and_then(Value::as_str) else {
                continue;
            };
            if cmd_id.is_empty() {
                continue;
            }
            let Some(command) = inner.commands.get_mut(cmd_id) else {
                continue;
            };
            if command.user_id != user_id
                || agent_id.is_empty()
                || command.claimed_agent_id.as_deref() != Some(agent_id)
            {
                rejected.push(Value::String(cmd_id.to_string()));
                continue;
            }
            if command.settled {
                continue;
            }
            let result_value = row.get("result").cloned().unwrap_or(Value::Null);
            let error_value = row.get("error").and_then(Value::as_str).map(str::to_string);
            command.result = Some(result_value.clone());
            command.error = error_value.clone();
            command.settled = true;
            let detached = command.caller_detached;
            if detached {
                inner.commands.remove(cmd_id);
            }
            resolved.push(json!({
                "id": cmd_id,
                "result": result_value,
                "error": error_value,
            }));
        }
        json!({
            "count": resolved.len(),
            "resolved": resolved,
            "rejected": rejected,
        })
    }

    // ── Streams ──────────────────────────────────────────────────────────

    pub fn resolve_streams(
        &self,
        frames: &[Value],
        agent_id: &str,
        user_id: &str,
        now: f64,
    ) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let mut streams = Map::new();
        for (cid, entry) in &inner.streams {
            streams.insert(
                cid.clone(),
                json!({
                    "updated_at": entry.updated_at,
                    "consumed_seq": entry.consumed_seq,
                    "bytes": entry.bytes,
                    "done": entry.done,
                    "done_seq": entry.done_seq,
                    "chunk_seqs": entry.chunks.keys().copied().collect::<Vec<i64>>(),
                }),
            );
        }
        let commands: Map<String, Value> = inner
            .commands
            .iter()
            .map(|(cid, command)| (cid.clone(), command.meta_snapshot(false)))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_resolve_streams_plan",
            &json!({
                "frames": frames,
                "agent_id": agent_id,
                "user_id": user_id,
                "now": now,
                "connected_window_s": config::connected_window_s(),
                "command_ttl_s": config::command_ttl_s(),
                "streams": Value::Object(streams),
                "commands": Value::Object(commands),
                "agents": Self::agents_liveness_snapshot(&inner),
            }),
        )?;

        for cid in plan
            .get("stale_ids")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if let Some(cid) = cid.as_str() {
                inner.streams.remove(cid);
            }
        }

        let mut settled = Vec::new();
        for cid in plan
            .get("stream_errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(cid) = cid.as_str() else {
                continue;
            };
            if let Some(command) = inner.commands.get_mut(cid) {
                let message = "Desktop stream exceeds its transfer bounds".to_string();
                command.stream_error = Some(message.clone());
                command.error = Some(message.clone());
                if !command.settled {
                    command.settled = true;
                }
                settled.push(json!({ "id": cid, "error": message }));
            }
        }

        if let Some(mutations) = plan.get("mutations").and_then(Value::as_object) {
            for (cid, mutation) in mutations {
                let entry = inner
                    .streams
                    .entry(cid.clone())
                    .or_insert_with(|| StreamRecord::new(now, user_id));
                entry.updated_at = mutation
                    .get("updated_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(now);
                entry.bytes = mutation.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                entry.done = mutation
                    .get("done")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(done_seq) = mutation.get("done_seq").and_then(Value::as_i64) {
                    entry.done_seq = Some(done_seq);
                }
                for chunk in mutation
                    .get("new_chunks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    let Some(items) = chunk.as_array() else {
                        continue;
                    };
                    let Some(seq) = items.first().and_then(Value::as_i64) else {
                        continue;
                    };
                    let kind = items
                        .get(1)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let data = items
                        .get(2)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    entry.chunks.insert(seq, (kind, data));
                }
            }
        }

        Ok(json!({
            "count": plan.get("count").cloned().unwrap_or(json!(0)),
            "unowned_ids": plan.get("unowned_ids").cloned().unwrap_or_else(|| json!([])),
            "settled": settled,
        }))
    }

    pub fn sweep_streams(&self, now: f64) -> DesktopResult<Vec<String>> {
        let mut inner = self.lock();
        if inner.streams.is_empty() {
            return Ok(Vec::new());
        }
        let mut streams = Map::new();
        for (cid, entry) in &inner.streams {
            streams.insert(cid.clone(), json!({ "updated_at": entry.updated_at }));
        }
        let commands: Map<String, Value> = inner
            .commands
            .iter()
            .map(|(cid, command)| (cid.clone(), command.meta_snapshot(false)))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_sweep_streams_plan",
            &json!({
                "now": now,
                "connected_window_s": config::connected_window_s(),
                "command_ttl_s": config::command_ttl_s(),
                "streams": Value::Object(streams),
                "commands": Value::Object(commands),
                "agents": Self::agents_liveness_snapshot(&inner),
            }),
        )?;
        let stale: Vec<String> = plan
            .get("stale_ids")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        for cid in &stale {
            inner.streams.remove(cid);
        }
        Ok(stale)
    }

    pub fn stream_frames(&self, cmd_id: &str, since_seq: i64, now: f64) -> DesktopResult<Value> {
        self.read_stream_frames(cmd_id, since_seq, now, None)
    }

    pub fn owned_command_stream(
        &self,
        cmd_id: &str,
        owner_scope: &str,
        now: f64,
    ) -> DesktopResult<Value> {
        let frames = self.read_stream_frames(cmd_id, 0, now, Some(owner_scope))?;
        if frames.is_null() {
            return Ok(Value::Null);
        }
        bridge_op(
            "desktop_bridge_reassemble_stream",
            &json!({"frames":frames[0],"done":frames[1]}),
        )
        .map_err(DesktopError::from)
    }

    fn read_stream_frames(
        &self,
        cmd_id: &str,
        since_seq: i64,
        now: f64,
        owner_scope: Option<&str>,
    ) -> DesktopResult<Value> {
        self.sweep_streams(now)?;
        let inner = self.lock();
        let Some(entry) = inner
            .streams
            .get(cmd_id)
            .filter(|entry| owner_scope.is_none_or(|owner| owner == entry.owner_scope))
        else {
            return Ok(Value::Null);
        };
        let frames: Vec<Value> = entry
            .chunks
            .range((
                std::ops::Bound::Excluded(since_seq),
                std::ops::Bound::Unbounded,
            ))
            .map(|(seq, (kind, data))| json!([seq, kind, data]))
            .collect();
        Ok(json!([frames, entry.done]))
    }

    pub fn stream_snapshot(&self, cmd_id: &str) -> Value {
        self.lock()
            .streams
            .get(cmd_id)
            .map(StreamRecord::snapshot)
            .unwrap_or(Value::Null)
    }

    // ── Liveness settlement ──────────────────────────────────────────────

    pub fn sweep_liveness(&self, now: f64) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let commands: Vec<Value> = inner
            .commands
            .values()
            .map(|command| command.meta_snapshot(false))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_expire_lost_agents_plan",
            &json!({
                "now": now,
                "connected_window_s": config::connected_window_s(),
                "agents": Self::agents_liveness_snapshot(&inner),
                "commands": commands,
            }),
        )?;
        let lost_agents = plan
            .get("lost_agents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in &lost_agents {
            let Some(agent_id) = item.get("agent_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(agent) = inner.agents.get_mut(agent_id) {
                if let Some(obj) = agent.as_object_mut() {
                    obj.insert(
                        "lost_epoch".into(),
                        item.get("connection_epoch").cloned().unwrap_or(Value::Null),
                    );
                }
            }
        }
        let mut settled = Vec::new();
        for item in plan
            .get("settled_commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let error = item
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(command) = inner.commands.get_mut(id) {
                if !command.settled {
                    command.error = error.clone();
                    command.device_lost = true;
                    command.settled = true;
                }
            }
            if item.get("pop").and_then(Value::as_bool).unwrap_or(false) {
                inner.commands.remove(id);
            }
            settled.push(json!({ "id": id, "error": error }));
        }
        Ok(json!({
            "lost_agents": lost_agents,
            "owners": plan.get("owners").cloned().unwrap_or_else(|| json!([])),
            "settled": settled,
        }))
    }

    pub fn next_liveness_deadline(&self, now: f64) -> Option<f64> {
        let window = config::connected_window_s();
        let inner = self.lock();
        inner
            .agents
            .values()
            .filter(|agent| agent.get("lost_epoch") != agent.get("connection_epoch"))
            .map(|agent| {
                agent
                    .get("last_seen")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    + window
            })
            .filter(|deadline| *deadline > now)
            .reduce(f64::min)
    }

    pub fn disconnect_credential(&self, key_id: &str, user_id: &str) -> DesktopResult<Value> {
        if key_id.is_empty() {
            return Ok(json!({ "removed_agents": [], "wire_agent_ids": [], "settled": [] }));
        }
        let mut inner = self.lock();
        let commands: Vec<Value> = inner
            .commands
            .values()
            .map(|command| command.meta_snapshot(false))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_disconnect_credential_plan",
            &json!({
                "key_id": key_id,
                "user_id": user_id,
                "agents": Self::agents_liveness_snapshot(&inner),
                "commands": commands,
            }),
        )?;
        let removed: Vec<String> = plan
            .get("removed_agents")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut wire_agent_ids: Vec<String> = removed
            .iter()
            .map(|agent_id| {
                inner
                    .agents
                    .remove(agent_id)
                    .and_then(|agent| agent["wire_agent_id"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| agent_id.clone())
            })
            .collect();
        wire_agent_ids.sort_unstable();
        wire_agent_ids.dedup();
        let mut settled = Vec::new();
        for cid in plan
            .get("settled_commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(cid) = cid.as_str() else {
                continue;
            };
            let message = "device credential revoked; the device was disconnected".to_string();
            if let Some(command) = inner.commands.get_mut(cid) {
                if !command.settled {
                    command.error = Some(message.clone());
                    command.settled = true;
                }
            }
            settled.push(json!({ "id": cid, "error": message }));
        }
        Ok(
            json!({ "removed_agents": removed, "wire_agent_ids": wire_agent_ids, "settled": settled }),
        )
    }

    pub fn settle_lost_claims(
        &self,
        agent_id: &str,
        user_id: &str,
        active_command_ids: &[Value],
    ) -> DesktopResult<Value> {
        let mut inner = self.lock();
        let commands: Vec<Value> = inner
            .commands
            .values()
            .map(|command| command.meta_snapshot(false))
            .collect();
        let plan = bridge_op(
            "desktop_bridge_settle_lost_claims_plan",
            &json!({
                "agent_id": agent_id,
                "user_id": user_id,
                "active_command_ids": active_command_ids,
                "commands": commands,
            }),
        )?;
        let mut settled = Vec::new();
        for cid in plan
            .get("settled_commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(cid) = cid.as_str() else {
                continue;
            };
            let message = "the device restarted while running this command; its outcome \
                           is unknown and it was not run again"
                .to_string();
            if let Some(command) = inner.commands.get_mut(cid) {
                if !command.settled {
                    command.error = Some(message.clone());
                    command.settled = true;
                }
            }
            settled.push(json!({ "id": cid, "error": message }));
        }
        Ok(json!({ "settled": settled }))
    }

    // ── Device routing decisions ─────────────────────────────────────────

    pub fn addressing_enqueue_error(
        &self,
        target_agent_id: Option<&str>,
        user_id: &str,
        now: f64,
    ) -> DesktopResult<Value> {
        let window = config::connected_window_s();
        let online = {
            let inner = self.lock();
            inner
                .agents
                .values()
                .filter(|agent| {
                    agent.get("user_id").and_then(Value::as_str) == Some(user_id)
                        && now
                            - agent
                                .get("last_seen")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0)
                            < window
                })
                .map(Self::agent_public)
                .collect::<Vec<Value>>()
        };
        Ok(bridge_op(
            "desktop_bridge_addressing_enqueue_error",
            &json!({
                "target_agent_id": target_agent_id,
                "user_id": user_id,
                "online_agents": online,
            }),
        )?)
    }

    pub fn config_snapshot(&self) -> Value {
        json!({
            "protocol_version": config::protocol_version(),
            "connected_window_s": config::connected_window_s(),
            "command_ttl_s": config::command_ttl_s(),
            "command_batch_limit": config::command_batch_limit(),
        })
    }

    pub fn reset(&self) {
        let mut inner = self.lock();
        inner.last_poll = 0.0;
        inner.agents.clear();
        inner.commands.clear();
        inner.streams.clear();
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_agents_projects_running_count_without_leaking_active_command_ids() {
        let engine = DesktopEngine::new();
        let meta = json!({
            "agent_id": "local-pc",
            "protocol_version": 3,
            "execution_slots": 4,
            "active_command_ids": ["cmd-1", "cmd-2"],
            "rtt_ms": 23,
        });
        engine
            .register_agent(AgentRegistration {
                agent_id: "bound-key",
                meta: meta.as_object().unwrap(),
                user_id: "[1,\"\"]",
                key_id: "process:desktop-agent",
                now: 100.0,
                merged_manifest: Value::Null,
                resync_required: false,
            })
            .unwrap();

        let online = engine.list_agents(105.0, Some("[1,\"\"]"));
        assert_eq!(online.len(), 1);
        assert_eq!(online[0]["online"], json!(true));
        assert_eq!(online[0]["running"], json!(2));
        assert_eq!(online[0]["rtt_ms"], json!(23));
        assert!(online[0].get("active_command_ids").is_none());
        assert!(online[0].get("wire_agent_id").is_none());

        let with_wire = engine.list_agents_with_wire_id(105.0, Some("[1,\"\"]"));
        assert_eq!(with_wire[0].0.as_deref(), Some("local-pc"));

        let offline = engine.list_agents(200.0, Some("[1,\"\"]"));
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0]["online"], json!(false));
        assert_eq!(offline[0]["running"], json!(0));
        assert!(offline[0].get("active_command_ids").is_none());
    }
}
