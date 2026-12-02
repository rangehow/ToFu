//! Stateful queue, coalescing, byte-accounting, priority handout, and compaction
//! planner for `IncrementalOperationBuffer` (`lib/translate/_operation_buffer.py`).
//!
//! Python retains `threading.Condition`, the anonymous `_spool` file I/O, and
//! the opaque Python `_terminal_item` reference; Rust owns all queue state,
//! narration-before-reasoning priority ordering, selective discard, and
//! reclamation planning.

use crate::error::{StudioError, StudioResult};
use crate::translate::text_ratios::TaggedKey;
use crate::util::req_str;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

pub const NARRATION: &str = "narration";
pub const REASONING: &str = "reasoning";

pub fn segment_kind_str(key_str: &str) -> &'static str {
    if key_str.starts_with("thinking:") {
        REASONING
    } else {
        NARRATION
    }
}

pub fn segment_kind_key(key: &TaggedKey) -> &'static str {
    match key {
        TaggedKey::Int(_) => NARRATION,
        TaggedKey::Str(s) => segment_kind_str(s),
    }
}

#[derive(Default)]
struct OpBufferState {
    pending_narration: VecDeque<TaggedKey>,
    pending_reasoning: VecDeque<TaggedKey>,
    segments: IndexMap<TaggedKey, (u64, u64)>,
    live_bytes: u64,
    stored_bytes: u64,
    has_terminal: bool,
    terminal_queued: bool,
    closed: bool,
    idle_retired: bool,
    dropped_segments: usize,
    peak_depth: usize,
    spool_open: bool,
}

impl OpBufferState {
    fn depth(&self) -> usize {
        self.pending_narration.len() + self.pending_reasoning.len() + usize::from(self.has_terminal)
    }

    fn accepting(&self) -> bool {
        !self.closed && !self.terminal_queued
    }

    fn close_state(&mut self) {
        self.closed = true;
        self.pending_narration.clear();
        self.pending_reasoning.clear();
        self.has_terminal = false;
        self.segments.clear();
        self.live_bytes = 0;
        self.stored_bytes = 0;
        self.spool_open = false;
    }

    fn plan_reclaim(&self) -> Value {
        if !self.spool_open {
            return json!({"action": "none"});
        }
        if self.live_bytes == 0 {
            return json!({"action": "truncate"});
        }
        if self.stored_bytes <= self.live_bytes.saturating_mul(2) {
            return json!({"action": "none"});
        }
        let entries: Vec<[u64; 2]> = self
            .segments
            .values()
            .map(|&(offset, length)| [offset, length])
            .collect();
        json!({
            "action": "compact",
            "entries": entries,
        })
    }

    fn snapshot(&self) -> Value {
        json!({
            "depth": self.depth(),
            "peakDepth": self.peak_depth,
            "droppedSegments": self.dropped_segments,
            "terminalQueued": self.terminal_queued,
            "pendingTextBytes": self.live_bytes,
            "spoolBytes": self.stored_bytes,
            "spoolOpen": self.spool_open,
        })
    }
}

#[derive(Default)]
pub struct OpBufferRegistry {
    next_handle: u64,
    buffers: HashMap<u64, OpBufferState>,
}

impl OpBufferRegistry {
    fn get(&self, payload: &Value) -> StudioResult<&OpBufferState> {
        let h = req_handle(payload)?;
        self.buffers
            .get(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown op buffer handle {h}")))
    }

    fn get_mut(&mut self, payload: &Value) -> StudioResult<&mut OpBufferState> {
        let h = req_handle(payload)?;
        self.buffers
            .get_mut(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown op buffer handle {h}")))
    }

    pub fn op_segment_kind(&self, payload: &Value) -> StudioResult<Value> {
        let v = payload
            .get("key")
            .ok_or_else(|| StudioError::value_error("missing field 'key'"))?;
        let key = TaggedKey::from_value(v)?;
        Ok(json!(segment_kind_key(&key)))
    }

    pub fn op_new(&mut self) -> StudioResult<Value> {
        self.next_handle += 1;
        let h = self.next_handle;
        self.buffers.insert(h, OpBufferState::default());
        Ok(json!({
            "handle": h,
            "depth": 0,
            "closed": false,
            "accepting": true,
        }))
    }

    pub fn op_drop(&mut self, payload: &Value) -> StudioResult<Value> {
        if let Ok(h) = req_handle(payload) {
            self.buffers.remove(&h);
        }
        Ok(json!(true))
    }

    pub fn op_set_stored_bytes(&mut self, payload: &Value) -> StudioResult<Value> {
        let stored_bytes = req_u64(payload, "stored_bytes")?;
        let buf = self.get_mut(payload)?;
        buf.spool_open = true;
        buf.stored_bytes = stored_bytes;
        Ok(json!(true))
    }

    pub fn op_put_segment(&mut self, payload: &Value) -> StudioResult<Value> {
        let check_only = payload
            .get("check_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let buf = self.get_mut(payload)?;
        if buf.closed || buf.terminal_queued {
            return Ok(json!({
                "code": -1,
                "depth": buf.depth(),
                "closed": buf.closed,
                "accepting": false,
                "reclaim": {"action": "none"},
            }));
        }
        if check_only {
            return Ok(json!({
                "code": 0,
                "depth": buf.depth(),
                "closed": buf.closed,
                "accepting": true,
                "reclaim": {"action": "none"},
            }));
        }

        let key = TaggedKey::from_value(
            payload
                .get("key")
                .ok_or_else(|| StudioError::value_error("missing field 'key'"))?,
        )?;
        let offset = req_u64(payload, "offset")?;
        let length = req_u64(payload, "length")?;
        let stored_bytes = req_u64(payload, "stored_bytes")?;

        buf.spool_open = true;
        buf.stored_bytes = stored_bytes;
        let prev = buf.segments.insert(key.clone(), (offset, length));
        if let Some((_, prev_len)) = prev {
            buf.live_bytes = buf.live_bytes + length - prev_len;
        } else {
            buf.live_bytes += length;
            if segment_kind_key(&key) == REASONING {
                buf.pending_reasoning.push_back(key);
            } else {
                buf.pending_narration.push_back(key);
            }
        }
        let d = buf.depth();
        if d > buf.peak_depth {
            buf.peak_depth = d;
        }
        let reclaim = buf.plan_reclaim();
        Ok(json!({
            "code": 0,
            "depth": d,
            "closed": buf.closed,
            "accepting": buf.accepting(),
            "reclaim": reclaim,
        }))
    }

    pub fn op_put_terminal(&mut self, payload: &Value) -> StudioResult<Value> {
        let replace = payload
            .get("replace")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let discard_segments = payload
            .get("discard_segments")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut preserve: HashSet<TaggedKey> = HashSet::new();
        if let Some(arr) = payload.get("preserve_keys").and_then(Value::as_array) {
            for item in arr {
                preserve.insert(TaggedKey::from_value(item)?);
            }
        }

        let buf = self.get_mut(payload)?;
        if buf.closed || (buf.terminal_queued && !replace) {
            return Ok(json!({
                "dropped": -1,
                "depth": buf.depth(),
                "closed": buf.closed,
                "accepting": buf.accepting(),
                "reclaim": {"action": "none"},
            }));
        }

        let mut dropped: usize = 0;
        let mut reclaim = json!({"action": "none"});
        if replace && discard_segments {
            for queue in [&mut buf.pending_narration, &mut buf.pending_reasoning] {
                let mut retained = VecDeque::new();
                while let Some(key) = queue.pop_front() {
                    if preserve.contains(&key) {
                        retained.push_back(key);
                        continue;
                    }
                    if let Some((_, len)) = buf.segments.shift_remove(&key) {
                        buf.live_bytes = buf.live_bytes.saturating_sub(len);
                    }
                    dropped += 1;
                }
                *queue = retained;
            }
            reclaim = buf.plan_reclaim();
        }
        buf.dropped_segments += dropped;
        buf.has_terminal = true;
        buf.terminal_queued = true;
        let d = buf.depth();
        if d > buf.peak_depth {
            buf.peak_depth = d;
        }
        Ok(json!({
            "dropped": dropped,
            "depth": d,
            "closed": buf.closed,
            "accepting": false,
            "reclaim": reclaim,
        }))
    }

    pub fn op_begin_get(&mut self, payload: &Value) -> StudioResult<Value> {
        let buf = self.get_mut(payload)?;
        if buf.depth() == 0 {
            if !buf.closed {
                buf.idle_retired = true;
            }
            buf.close_state();
            return Ok(json!({
                "action": "empty",
                "depth": 0,
                "closed": true,
                "accepting": false,
            }));
        }
        if let Some(key) = buf.pending_narration.front() {
            let &(offset, length) = buf
                .segments
                .get(key)
                .ok_or_else(|| StudioError::runtime_error("missing narration segment range"))?;
            return Ok(json!({
                "action": "segment",
                "kind": NARRATION,
                "key": key.to_value(),
                "offset": offset,
                "length": length,
            }));
        }
        if let Some(key) = buf.pending_reasoning.front() {
            let &(offset, length) = buf
                .segments
                .get(key)
                .ok_or_else(|| StudioError::runtime_error("missing reasoning segment range"))?;
            return Ok(json!({
                "action": "segment",
                "kind": REASONING,
                "key": key.to_value(),
                "offset": offset,
                "length": length,
            }));
        }
        buf.close_state();
        Ok(json!({
            "action": "terminal",
            "depth": 0,
            "closed": true,
            "accepting": false,
        }))
    }

    pub fn op_finish_get_segment(&mut self, payload: &Value) -> StudioResult<Value> {
        let kind = req_str(payload, "kind")?;
        let buf = self.get_mut(payload)?;
        let popped = match kind {
            NARRATION => buf.pending_narration.pop_front(),
            REASONING => buf.pending_reasoning.pop_front(),
            _ => {
                return Err(StudioError::value_error(format!(
                    "unknown segment kind: {kind}"
                )))
            }
        };
        if let Some(key) = popped {
            if let Some((_, len)) = buf.segments.shift_remove(&key) {
                buf.live_bytes = buf.live_bytes.saturating_sub(len);
            }
        }
        let reclaim = buf.plan_reclaim();
        Ok(json!({
            "depth": buf.depth(),
            "closed": buf.closed,
            "accepting": buf.accepting(),
            "reclaim": reclaim,
        }))
    }

    pub fn op_commit_truncate(&mut self, payload: &Value) -> StudioResult<Value> {
        let buf = self.get_mut(payload)?;
        buf.stored_bytes = 0;
        Ok(json!(true))
    }

    pub fn op_commit_reclaim(&mut self, payload: &Value) -> StudioResult<Value> {
        let offsets = payload
            .get("offsets")
            .and_then(Value::as_array)
            .ok_or_else(|| StudioError::value_error("missing 'offsets' array"))?;
        let buf = self.get_mut(payload)?;
        if offsets.len() != buf.segments.len() {
            return Err(StudioError::value_error("reclaim offset count mismatch"));
        }
        for ((_, (offset, _)), new_off_val) in buf.segments.iter_mut().zip(offsets.iter()) {
            *offset = new_off_val
                .as_u64()
                .ok_or_else(|| StudioError::value_error("invalid reclaim offset"))?;
        }
        buf.stored_bytes = buf.live_bytes;
        Ok(json!(true))
    }

    pub fn op_close(&mut self, payload: &Value) -> StudioResult<Value> {
        let buf = self.get_mut(payload)?;
        buf.close_state();
        Ok(json!({
            "depth": 0,
            "closed": true,
            "accepting": false,
        }))
    }

    pub fn op_retired_for_idle(&self, payload: &Value) -> StudioResult<Value> {
        let buf = self.get(payload)?;
        Ok(json!(buf.idle_retired))
    }

    pub fn op_snapshot(&self, payload: &Value) -> StudioResult<Value> {
        let buf = self.get(payload)?;
        Ok(buf.snapshot())
    }
}

fn req_handle(payload: &Value) -> StudioResult<u64> {
    payload
        .get("handle")
        .and_then(Value::as_u64)
        .ok_or_else(|| StudioError::value_error("missing u64 field 'handle'"))
}

fn req_u64(payload: &Value, key: &str) -> StudioResult<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| StudioError::value_error(format!("missing u64 field '{key}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_narration_before_reasoning_and_discard() {
        let mut reg = OpBufferRegistry::default();
        let h = reg.op_new().unwrap()["handle"].as_u64().unwrap();

        reg.op_put_segment(&json!({
            "handle": h, "key": ["s", "thinking:llm-1"],
            "offset": 0, "length": 10, "stored_bytes": 10,
        }))
        .unwrap();
        reg.op_put_segment(&json!({
            "handle": h, "key": ["s", "text:llm-1"],
            "offset": 10, "length": 15, "stored_bytes": 25,
        }))
        .unwrap();

        // Narration hands out before reasoning.
        let g1 = reg.op_begin_get(&json!({"handle": h})).unwrap();
        assert_eq!(g1["action"], "segment");
        assert_eq!(g1["kind"], NARRATION);
        assert_eq!(g1["key"], json!(["s", "text:llm-1"]));
        reg.op_finish_get_segment(&json!({"handle": h, "kind": NARRATION}))
            .unwrap();

        // Selective discard preserving thinking:terminal drops thinking:llm-1.
        let pt = reg
            .op_put_terminal(&json!({
                "handle": h, "replace": true, "discard_segments": true,
                "preserve_keys": [["s", "thinking:terminal"]],
            }))
            .unwrap();
        assert_eq!(pt["dropped"], 1);
        assert_eq!(pt["reclaim"]["action"], "truncate");
    }
}
