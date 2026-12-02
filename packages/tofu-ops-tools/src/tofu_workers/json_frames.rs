#![forbid(unsafe_code)]
//! Pure-Rust JSON frame spool planning, snapshot aggregation, and canonical encoding.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

pub fn op_frame_plan_rotation(payload: &Value) -> RpcResult<Value> {
    let has_owner = payload
        .get("has_owner")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let current_bytes = payload
        .get("current_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let frame_bytes = payload
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("frame_bytes must be a non-negative integer"))?;
    let segment_bytes = payload
        .get("segment_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);

    let rotate = !has_owner || current_bytes.saturating_add(frame_bytes) > segment_bytes;
    let offset = if rotate { 0 } else { current_bytes };
    let new_byte_count = offset.saturating_add(frame_bytes);

    Ok(json!({
        "rotate": rotate,
        "offset": offset,
        "new_byte_count": new_byte_count,
    }))
}

pub fn op_frame_snapshot(payload: &Value) -> RpcResult<Value> {
    let counts = payload
        .get("file_byte_counts")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("file_byte_counts must be an array"))?;

    let mut total_bytes: u64 = 0;
    for entry in counts {
        let size = entry.as_u64().ok_or_else(|| {
            RpcError::value_error("file_byte_counts elements must be non-negative integers")
        })?;
        total_bytes = total_bytes.saturating_add(size);
    }

    Ok(json!({
        "event_spool_files": counts.len(),
        "event_spool_bytes": total_bytes,
    }))
}

pub fn op_canonical_json_frame(payload: &Value) -> RpcResult<Value> {
    let Some(frame) = payload.get("frame") else {
        return Err(RpcError::value_error("missing frame"));
    };
    let text = serde_json::to_string(frame)
        .map_err(|err| RpcError::value_error(format!("failed to serialize frame: {err}")))?;
    Ok(json!({
        "text": text,
        "byte_len": text.len(),
        "frame": frame,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_plan_tracks_segment_boundary() {
        let first = op_frame_plan_rotation(&json!({
            "has_owner": false,
            "current_bytes": 0,
            "frame_bytes": 40,
            "segment_bytes": 100,
        }))
        .unwrap();
        assert_eq!(first["rotate"], true);
        assert_eq!(first["offset"], 0);
        assert_eq!(first["new_byte_count"], 40);

        let fits = op_frame_plan_rotation(&json!({
            "has_owner": true,
            "current_bytes": 40,
            "frame_bytes": 60,
            "segment_bytes": 100,
        }))
        .unwrap();
        assert_eq!(fits["rotate"], false);
        assert_eq!(fits["offset"], 40);
        assert_eq!(fits["new_byte_count"], 100);

        let overflow = op_frame_plan_rotation(&json!({
            "has_owner": true,
            "current_bytes": 100,
            "frame_bytes": 1,
            "segment_bytes": 100,
        }))
        .unwrap();
        assert_eq!(overflow["rotate"], true);
        assert_eq!(overflow["offset"], 0);
        assert_eq!(overflow["new_byte_count"], 1);
    }

    #[test]
    fn snapshot_and_canonical_frame() {
        let snap = op_frame_snapshot(&json!({ "file_byte_counts": [128, 256, 64] })).unwrap();
        assert_eq!(snap["event_spool_files"], 3);
        assert_eq!(snap["event_spool_bytes"], 448);

        let canon = op_canonical_json_frame(&json!({
            "frame": { "channel": "chat", "body": "译文", "seq": 1 }
        }))
        .unwrap();
        assert_eq!(
            canon["text"],
            "{\"channel\":\"chat\",\"body\":\"译文\",\"seq\":1}"
        );
        assert_eq!(
            canon["byte_len"],
            "{\"channel\":\"chat\",\"body\":\"译文\",\"seq\":1}".len()
        );
    }
}
