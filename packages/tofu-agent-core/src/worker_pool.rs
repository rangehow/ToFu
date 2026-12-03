//! Pure-Rust native worker pool input/output frame planners and stateful LRU idle pool.
//!
//! Mirrors `lib/agent_core/native_worker_pool.py` (`_Input`, `_Worker._pump`,
//! and `NativeWorkerPool`).

use std::collections::{HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::archive_policy::{build_worker_wire_frame, validate_worker_envelope};
use crate::limits::parse_exact_u64;
use crate::CoreError;

fn proc_err(msg: &str) -> CoreError {
    CoreError::typed("NativeProcessError", msg)
}

fn cfg_err(msg: &str) -> CoreError {
    CoreError::typed("NativeConfigurationError", msg)
}

/// Plan one `_Input.write(raw)` packet over the persistent native worker wire protocol.
pub fn worker_input_plan_write(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let closed = p.get("closed").and_then(Value::as_bool).unwrap_or(false);
    let done = p.get("done").and_then(Value::as_bool).unwrap_or(false);
    if closed || done {
        return Ok(json!({
            "ok": false,
            "error_class": "BrokenPipeError",
            "error": "native invocation input is closed",
        }));
    }
    if !p
        .get("raw_ends_with_nl")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(proc_err("native invocation frame incomplete"));
    }
    let first = p.get("first").and_then(Value::as_bool).unwrap_or(false);
    let encoded = p
        .get("is_encoded_object_frame")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = p.get("owner").and_then(Value::as_u64).unwrap_or(0);
    let sequence = p.get("sequence").and_then(Value::as_u64).unwrap_or(0);
    let worker_contract = p
        .get("worker_contract")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parsed_value = p.get("parsed_value");

    if first || !encoded {
        let Some(obj) = parsed_value.and_then(Value::as_object) else {
            return Err(proc_err("native invocation frame is not an object"));
        };
        if first
            && (obj.get("type").and_then(Value::as_str) != Some("configure")
                || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner))
        {
            return Err(proc_err(
                "native worker requires owned initial configuration",
            ));
        }
    }

    let kind = if first {
        "worker_run"
    } else {
        "worker_control"
    };
    let limit = if first {
        p.get("configuration_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    } else {
        p.get("frame_bytes").and_then(Value::as_u64).unwrap_or(0)
    };
    let raw_len = p.get("raw_len").and_then(Value::as_u64).unwrap_or(0);
    if raw_len.saturating_sub(1) > limit {
        return Err(proc_err("native invocation frame exceeds original budget"));
    }

    if encoded {
        let header = build_worker_wire_frame(worker_contract, kind, owner, sequence, None)?;
        let prefix = header.get(..header.len().saturating_sub(2)).unwrap_or("");
        let field_sep = if first {
            ",\"configuration\":"
        } else {
            ",\"frame\":"
        };
        Ok(json!({
            "ok": true,
            "mode": "splice",
            "header_prefix": prefix,
            "field_sep": field_sep,
            "suffix": "}\n",
        }))
    } else {
        let packet = build_worker_wire_frame(
            worker_contract,
            kind,
            owner,
            sequence,
            parsed_value.filter(|v| !v.is_null()),
        )?;
        Ok(json!({
            "ok": true,
            "mode": "packet",
            "packet": packet,
        }))
    }
}

/// Validate and classify one line read by `_Worker._pump`.
pub fn worker_pump_classify_frame(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let obj = value
        .as_object()
        .ok_or_else(|| proc_err("native worker envelope is not an object"))?;
    let worker_contract = p
        .get("worker_contract")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = p.get("owner").and_then(Value::as_u64).unwrap_or(0);
    let worker_sequence = p
        .get("worker_sequence")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let started_done = p
        .get("started_done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let closing = p.get("closing").and_then(Value::as_bool).unwrap_or(false);
    let closed_frame_done = p
        .get("closed_frame_done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_lease = p.get("has_lease").and_then(Value::as_bool).unwrap_or(false);
    let lease_done = p
        .get("lease_done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lease_sequence = p.get("lease_sequence").and_then(Value::as_u64).unwrap_or(0);
    let frame_bytes = p.get("frame_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;

    if !started_done {
        validate_worker_envelope(
            value,
            worker_contract,
            "worker_ready",
            owner,
            0,
            &["cached_encodings".to_owned()],
        )?;
        if obj.get("cached_encodings").and_then(parse_exact_u64) != Some(0) {
            return Err(proc_err("native worker initial cache differs"));
        }
        return Ok(json!({ "action": "started" }));
    }

    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "worker_closed" && closing {
        if closed_frame_done {
            return Err(proc_err("duplicate native close acknowledgement"));
        }
        validate_worker_envelope(
            value,
            worker_contract,
            "worker_closed",
            owner,
            worker_sequence.saturating_add(1),
            &[],
        )?;
        return Ok(json!({ "action": "closed" }));
    }

    if !has_lease {
        return Err(proc_err("idle native worker emitted unsolicited output"));
    }

    if ty == "worker_ready" {
        if lease_done {
            return Err(proc_err("duplicate native invocation readiness"));
        }
        validate_worker_envelope(
            value,
            worker_contract,
            "worker_ready",
            owner,
            lease_sequence,
            &["cached_encodings".to_owned()],
        )?;
        let cached = obj.get("cached_encodings").and_then(parse_exact_u64);
        if cached.is_none_or(|c| c > 2) {
            return Err(proc_err("native worker cache witness differs"));
        }
        return Ok(json!({ "action": "ready" }));
    }

    validate_worker_envelope(
        value,
        worker_contract,
        "worker_event",
        owner,
        lease_sequence,
        &["frame".to_owned()],
    )?;
    let frame = obj
        .get("frame")
        .filter(|v| v.is_object())
        .ok_or_else(|| proc_err("native worker inner frame differs"))?;
    let mut raw =
        serde_json::to_string(frame).map_err(|_| proc_err("native worker inner frame differs"))?;
    if raw.len() > frame_bytes {
        return Err(proc_err("native worker original output budget exceeded"));
    }
    raw.push('\n');
    Ok(json!({ "action": "event", "raw": raw }))
}

/// Stateful LRU idle worker pool handle held in `RpcState.worker_pools`.
#[derive(Debug)]
pub struct WorkerPoolState {
    idle_workers: usize,
    /// FIFO idle queue of `(worker_id, key_str)` mirroring Python's `OrderedDict`.
    idle: VecDeque<(u64, String)>,
}

impl WorkerPoolState {
    pub fn new(idle_workers_val: &Value) -> Result<Self, CoreError> {
        let cap = parse_exact_u64(idle_workers_val)
            .ok_or_else(|| cfg_err("native idle reuse hint must be nonnegative"))?;
        Ok(Self {
            idle_workers: cap as usize,
            idle: VecDeque::new(),
        })
    }

    pub fn acquire_plan(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let phase = p.get("phase").and_then(Value::as_str).unwrap_or("select");
        let closed = p.get("closed").and_then(Value::as_bool).unwrap_or(false);
        match phase {
            "select" => {
                if closed {
                    return Err(cfg_err("native worker owner is closed"));
                }
                let key = p.get("key").and_then(Value::as_str).unwrap_or("");
                let dead: HashSet<u64> = p
                    .get("retired_or_exited_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let mut close_ids: Vec<u64> = Vec::new();
                let mut reuse_id: Option<u64> = None;
                let mut remaining = VecDeque::with_capacity(self.idle.len());
                while let Some((wid, wkey)) = self.idle.pop_front() {
                    if reuse_id.is_none() && wkey == key {
                        if dead.contains(&wid) {
                            close_ids.push(wid);
                        } else {
                            reuse_id = Some(wid);
                        }
                    } else {
                        remaining.push_back((wid, wkey));
                    }
                }
                self.idle = remaining;
                Ok(json!({
                    "reuse_worker_id": reuse_id,
                    "close_ids": close_ids,
                }))
            }
            "next_seq" => {
                if closed {
                    return Err(cfg_err("native worker owner is closing"));
                }
                let seq = p
                    .get("worker_sequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if seq == u64::MAX {
                    return Err(proc_err("native worker scope exhausted"));
                }
                Ok(json!({ "next_sequence": seq + 1 }))
            }
            "clear_idle" => {
                self.idle.clear();
                Ok(Value::Bool(true))
            }
            _ => Err(proc_err("native worker acquire phase invalid")),
        }
    }

    pub fn release_plan(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        if !p
            .get("owner_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(proc_err("native invocation owner differs"));
        }
        if !p
            .get("current_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(proc_err("native invocation scope is no longer owned"));
        }
        let worker_id = p.get("worker_id").and_then(Value::as_u64).unwrap_or(0);
        let key = p
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let reusable = p.get("healthy").and_then(Value::as_bool).unwrap_or(false)
            && p.get("stdin_closed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && p.get("frames_empty")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && p.get("ready").and_then(Value::as_bool).unwrap_or(false)
            && p.get("done").and_then(Value::as_bool).unwrap_or(false)
            && p.get("returncode_zero")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && !p
                .get("worker_retired")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && p.get("process_running")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && !p.get("closed").and_then(Value::as_bool).unwrap_or(false);

        self.idle.retain(|(wid, _)| *wid != worker_id);
        if reusable && self.idle_workers > 0 {
            self.idle.push_back((worker_id, key));
            let mut evict_ids = Vec::new();
            while self.idle.len() > self.idle_workers {
                if let Some((old_id, _)) = self.idle.pop_front() {
                    evict_ids.push(old_id);
                }
            }
            Ok(json!({
                "keep_idle": true,
                "evict_ids": evict_ids,
            }))
        } else {
            Ok(json!({
                "keep_idle": false,
                "evict_ids": [worker_id],
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_input_pump_and_pool_lru() {
        let plan = worker_input_plan_write(
            json!({
                "closed": false,
                "done": false,
                "first": true,
                "raw_ends_with_nl": true,
                "raw_len": 64,
                "is_encoded_object_frame": true,
                "parsed_value": {"type": "configure", "owner_user_id": 5},
                "owner": 5,
                "sequence": 1,
                "configuration_bytes": 1024,
                "frame_bytes": 512,
                "worker_contract": "v1",
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(plan["ok"], json!(true));
        assert_eq!(plan["mode"], json!("splice"));

        let pump = worker_pump_classify_frame(
            json!({
                "worker_contract": "v1",
                "owner": 5,
                "worker_sequence": 0,
                "started_done": false,
                "value": {
                    "version": "v1",
                    "type": "worker_ready",
                    "owner_user_id": 5,
                    "sequence": 0,
                    "cached_encodings": 0,
                },
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(pump["action"], json!("started"));

        let mut pool = WorkerPoolState::new(&json!(1)).unwrap();
        let r1 = pool
            .release_plan(
                json!({
                    "owner_matches": true,
                    "current_matches": true,
                    "worker_id": 10,
                    "key": "k1",
                    "healthy": true,
                    "stdin_closed": true,
                    "frames_empty": true,
                    "ready": true,
                    "done": true,
                    "returncode_zero": true,
                    "worker_retired": false,
                    "process_running": true,
                    "closed": false,
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(r1["keep_idle"], json!(true));
        assert_eq!(r1["evict_ids"], json!([]));

        let r2 = pool
            .release_plan(
                json!({
                    "owner_matches": true,
                    "current_matches": true,
                    "worker_id": 11,
                    "key": "k2",
                    "healthy": true,
                    "stdin_closed": true,
                    "frames_empty": true,
                    "ready": true,
                    "done": true,
                    "returncode_zero": true,
                    "worker_retired": false,
                    "process_running": true,
                    "closed": false,
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(r2["keep_idle"], json!(true));
        assert_eq!(r2["evict_ids"], json!([10]));
    }
}
