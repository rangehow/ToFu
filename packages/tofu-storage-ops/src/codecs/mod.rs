//! Pure-Rust storage codecs (`lib/storage/tofudb_migration/codecs.py` cutover).
//!
//! Implements:
//! - Projection reference deduplication codec
//! - Archived message zlib+base64 codec
//! - Command receipt v1/v2 key/identity/zlib codec
//! - Task event binary zlib payload codec
//! - Task result field zlib+base64 codec
//! - Projection head state, change envelope, tool result content digest, record loader

use std::collections::{BTreeMap, HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::rpc::{RpcError, RpcResult};

pub const STORAGE_PROJECTION_CODEC_KEY: &str = "_tofuStorageProjectionCodec";
pub const STORAGE_PROJECTION_CODEC_VERSION: i64 = 1;
pub const STORAGE_PROJECTION_MAX_HYDRATION_RATIO: usize = 2;

pub const ARCHIVED_MESSAGE_CODEC_KEY: &str = "_tofuArchivedMessageCodec";
pub const ARCHIVED_MESSAGE_CODEC_VERSION: i64 = 1;
pub const ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const ARCHIVED_MESSAGE_ENCODING: &str = "zlib-base64";

pub const COMPRESSED_RECEIPT_MAGIC: &[u8] = b"tofu.receipt.zlib.v1\x00";
const RECEIPT_MAGIC_PREFIX: &[u8] = b"tofu.receipt.";
const COMMAND_KEY_DOMAIN: &[u8] = b"tofu.command-receipt.command.v2\x00";
const COMMAND_ID_REUSED_MESSAGE: &str = "command_id was already committed with a different request";

pub const TASK_EVENT_COMPRESSION_MIN_BYTES: usize = 64 * 1024;
pub const COMPRESSED_TASK_EVENT_MAGIC: &[u8] = b"tofu.task-event.zlib.v1\x00";
const TASK_EVENT_MAGIC_PREFIX: &[u8] = b"tofu.task-event.";

pub const TASK_RESULT_FIELD_CODEC_KEY: &str = "_tofuTaskResultFieldCodec";
pub const TASK_RESULT_FIELD_CODEC_VERSION: i64 = 1;
pub const TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES: usize = 32 * 1024;
const TASK_RESULT_FIELD_ENCODING: &str = "zlib-base64";
pub const TASK_RESULT_COMPRESSIBLE_FIELDS: &[&str] = &[
    "segments",
    "metadata",
    "tool_rounds",
    "content",
    "thinking",
    "error",
];

pub const PROJECTION_HEAD_MAX_PATCHES: i64 = 64;
pub const PROJECTION_HEAD_MAX_PATCH_BYTES: i64 = 1024 * 1024;
const CONVERSATION_SYNC_EVENT_CONTRACT: &str = "tofu.conversation-sync.event/v1";

// ── Shared canonical JSON & zlib helpers ─────────────────────────────────────

/// Recursively sort all JSON object keys in Unicode code-point (UTF-8) order,
/// matching `orjson.dumps(..., option=orjson.OPT_SORT_KEYS)` and `json.dumps(..., sort_keys=True)`.
pub fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (k, v) in map {
                btree.insert(k.clone(), sort_json_keys(v));
            }
            let mut out = Map::with_capacity(btree.len());
            for (k, v) in btree {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

/// Compact UTF-8 canonical JSON (`ensure_ascii=False, sort_keys=True, separators=(',', ':')`).
pub fn canonical_json_utf8(value: &Value) -> Result<String, RpcError> {
    serde_json::to_string(&sort_json_keys(value))
        .map_err(|e| RpcError::value(format!("value is not serializable: {e}")))
}

/// Compact ASCII canonical JSON (`ensure_ascii=True, sort_keys=True, separators=(',', ':')`),
/// byte-for-byte identical to Python `json.dumps(v, sort_keys=True, separators=(',', ':'), ensure_ascii=True)`.
pub fn canonical_json_ascii(value: &Value) -> Result<String, RpcError> {
    let utf8 = canonical_json_utf8(value)?;
    Ok(escape_non_ascii_json(&utf8))
}

pub fn escape_non_ascii_json(json_str: &str) -> String {
    if json_str.is_ascii() {
        return json_str.to_owned();
    }
    let mut out = String::with_capacity(json_str.len() + 16);
    for ch in json_str.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let code = ch as u32;
            if code <= 0xFFFF {
                out.push_str(&format!("\\u{code:04x}"));
            } else {
                let adjusted = code - 0x10000;
                let high = 0xD800 + (adjusted >> 10);
                let low = 0xDC00 + (adjusted & 0x3FF);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Compress with zlib at level 1 (matching Python `zlib.compress(data, level=1)`).
pub fn zlib_compress_level(raw: &[u8], level: u32) -> Result<Vec<u8>, String> {
    let mut comp = Compress::new(Compression::new(level), true);
    let mut out = Vec::with_capacity(raw.len() / 2 + 64);
    let mut buf = [0u8; 16384];
    let mut in_pos = 0usize;
    loop {
        let before_in = comp.total_in() as usize;
        let before_out = comp.total_out() as usize;
        let flush = if in_pos >= raw.len() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = comp
            .compress(&raw[in_pos..], &mut buf, flush)
            .map_err(|e| format!("zlib compress failed: {e}"))?;
        let consumed = (comp.total_in() as usize) - before_in;
        let produced = (comp.total_out() as usize) - before_out;
        in_pos += consumed;
        if produced > 0 {
            out.extend_from_slice(&buf[..produced]);
        }
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 && in_pos >= raw.len() {
                    return Err("zlib compress stalled".into());
                }
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZlibDecodeError {
    Corrupt,
    LengthMismatch,
}

/// Strictly bounded zlib decompression matching Python's:
/// `raw = decompressor.decompress(compressed, expected_len + 1)`
/// plus `len(raw) == expected_len and eof and not unconsumed_tail and not unused_data`.
pub fn zlib_decompress_exact(
    compressed: &[u8],
    expected_len: usize,
) -> Result<Vec<u8>, ZlibDecodeError> {
    if compressed.is_empty() {
        return Err(ZlibDecodeError::Corrupt);
    }
    let mut decomp = Decompress::new(true);
    let mut out = Vec::with_capacity(expected_len.min(1024 * 1024));
    let mut scratch = [0u8; 16384];
    let mut in_pos = 0usize;
    let mut stream_end = false;
    loop {
        let remaining_cap = (expected_len + 1).saturating_sub(out.len());
        if remaining_cap == 0 {
            return Err(ZlibDecodeError::LengthMismatch);
        }
        let chunk_cap = scratch.len().min(remaining_cap);
        let before_in = decomp.total_in() as usize;
        let before_out = decomp.total_out() as usize;
        let status = decomp
            .decompress(
                &compressed[in_pos..],
                &mut scratch[..chunk_cap],
                FlushDecompress::None,
            )
            .map_err(|_| ZlibDecodeError::Corrupt)?;
        let consumed = (decomp.total_in() as usize) - before_in;
        let produced = (decomp.total_out() as usize) - before_out;
        in_pos += consumed;
        if produced > 0 {
            out.extend_from_slice(&scratch[..produced]);
            if out.len() > expected_len {
                return Err(ZlibDecodeError::LengthMismatch);
            }
        }
        match status {
            Status::StreamEnd => {
                stream_end = true;
                break;
            }
            Status::Ok => {
                if consumed == 0 && produced == 0 {
                    break;
                }
            }
            Status::BufError => {
                if consumed == 0 && produced == 0 {
                    break;
                }
            }
        }
    }
    if !stream_end || in_pos != compressed.len() || out.len() != expected_len {
        return Err(ZlibDecodeError::LengthMismatch);
    }
    Ok(out)
}

/// Strictly bounded zlib decompression up to `max_len` bytes (no trailing data, EOF required).
pub fn zlib_decompress_bounded(
    compressed: &[u8],
    max_len: usize,
) -> Result<Vec<u8>, ZlibDecodeError> {
    if compressed.is_empty() {
        return Err(ZlibDecodeError::Corrupt);
    }
    let mut decomp = Decompress::new(true);
    let mut out = Vec::new();
    let mut scratch = [0u8; 16384];
    let mut in_pos = 0usize;
    let mut stream_end = false;
    loop {
        let remaining_cap = (max_len + 1).saturating_sub(out.len());
        if remaining_cap == 0 {
            return Err(ZlibDecodeError::LengthMismatch);
        }
        let chunk_cap = scratch.len().min(remaining_cap);
        let before_in = decomp.total_in() as usize;
        let before_out = decomp.total_out() as usize;
        let status = decomp
            .decompress(
                &compressed[in_pos..],
                &mut scratch[..chunk_cap],
                FlushDecompress::None,
            )
            .map_err(|_| ZlibDecodeError::Corrupt)?;
        let consumed = (decomp.total_in() as usize) - before_in;
        let produced = (decomp.total_out() as usize) - before_out;
        in_pos += consumed;
        if produced > 0 {
            out.extend_from_slice(&scratch[..produced]);
            if out.len() > max_len {
                return Err(ZlibDecodeError::LengthMismatch);
            }
        }
        match status {
            Status::StreamEnd => {
                stream_end = true;
                break;
            }
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 {
                    break;
                }
            }
        }
    }
    if !stream_end || in_pos != compressed.len() || out.len() > max_len {
        return Err(ZlibDecodeError::LengthMismatch);
    }
    Ok(out)
}

fn exact_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(default)
}

// ── 1. Projection codec ──────────────────────────────────────────────────────

fn proj_err(reason: &str) -> RpcError {
    RpcError::new(
        "ProjectionCodecError",
        format!("invalid stored projection codec: {reason}"),
    )
}

fn segment_tool_call_id(segment: &Map<String, Value>) -> &str {
    for key in ["id", "toolCallId"] {
        if let Some(Value::String(s)) = segment.get(key) {
            if !s.is_empty() {
                return s.as_str();
            }
        }
    }
    ""
}

fn is_projection_shape(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            matches!(map.get("segments"), Some(Value::Array(_)))
                && matches!(map.get("toolRounds"), Some(Value::Array(_)))
        }
        _ => false,
    }
}

fn unique_tool_rounds_by_id<'a>(
    tool_rounds: &'a [Value],
) -> HashMap<&'a str, &'a Map<String, Value>> {
    let mut indexed: HashMap<&'a str, &'a Map<String, Value>> = HashMap::new();
    let mut duplicate_ids: HashSet<&'a str> = HashSet::new();
    for candidate in tool_rounds {
        let Some(obj) = candidate.as_object() else {
            continue;
        };
        let Some(Value::String(id)) = obj.get("toolCallId") else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        if indexed.contains_key(id.as_str()) {
            duplicate_ids.insert(id.as_str());
            continue;
        }
        indexed.insert(id.as_str(), obj);
    }
    for dup in duplicate_ids {
        indexed.remove(dup);
    }
    indexed
}

fn unique_segment_tool_call_ids(segments: &[Value]) -> HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for candidate in segments {
        let Some(obj) = candidate.as_object() else {
            continue;
        };
        let id = segment_tool_call_id(obj);
        if !id.is_empty() {
            *counts.entry(id.to_owned()).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .filter_map(|(k, c)| if c == 1 { Some(k) } else { None })
        .collect()
}

pub fn encode_projection_for_storage(projection: &Value) -> RpcResult<Value> {
    if !is_projection_shape(projection) {
        return Ok(projection.clone());
    }
    let proj_map = projection.as_object().expect("checked object");
    if proj_map.contains_key(STORAGE_PROJECTION_CODEC_KEY) {
        return Err(proj_err("public projection uses the reserved codec key"));
    }
    let segments = proj_map["segments"].as_array().expect("checked array");
    let tool_rounds = proj_map["toolRounds"].as_array().expect("checked array");
    let tool_rounds_by_id = unique_tool_rounds_by_id(tool_rounds);
    let unique_segment_ids = unique_segment_tool_call_ids(segments);

    let mut encoded_segments: Option<Vec<Value>> = None;
    let mut references: Vec<Value> = Vec::new();

    for (segment_index, candidate) in segments.iter().enumerate() {
        let Some(seg_obj) = candidate.as_object() else {
            continue;
        };
        let tool_call_id = segment_tool_call_id(seg_obj);
        if !unique_segment_ids.contains(tool_call_id) {
            continue;
        }
        let Some(tool_round) = tool_rounds_by_id.get(tool_call_id) else {
            continue;
        };
        let input_from_tool_round = match (seg_obj.get("input"), tool_round.get("toolArgs")) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        let result_content_from_tool_round =
            match (seg_obj.get("result"), tool_round.get("toolContent")) {
                (Some(Value::Object(res_obj)), Some(tc)) => res_obj.get("content") == Some(tc),
                _ => false,
            };
        if !input_from_tool_round && !result_content_from_tool_round {
            continue;
        }
        let segs = encoded_segments.get_or_insert_with(|| segments.clone());
        let mut encoded_segment = seg_obj.clone();
        let mut reference = Map::new();
        reference.insert("segmentIndex".into(), Value::from(segment_index));
        reference.insert("toolCallId".into(), Value::from(tool_call_id));
        if input_from_tool_round {
            encoded_segment.shift_remove("input");
            reference.insert("inputFromToolRound".into(), Value::Bool(true));
        }
        if result_content_from_tool_round {
            if let Some(Value::Object(res_obj)) = seg_obj.get("result") {
                let mut encoded_result = res_obj.clone();
                encoded_result.shift_remove("content");
                encoded_segment.insert("result".into(), Value::Object(encoded_result));
                reference.insert("resultContentFromToolRound".into(), Value::Bool(true));
            }
        }
        segs[segment_index] = Value::Object(encoded_segment);
        references.push(Value::Object(reference));
    }

    let Some(encoded_segments) = encoded_segments else {
        return Ok(projection.clone());
    };
    if references.is_empty() {
        return Ok(projection.clone());
    }
    let mut encoded_projection = proj_map.clone();
    encoded_projection.insert("segments".into(), Value::Array(encoded_segments));
    encoded_projection.insert(
        STORAGE_PROJECTION_CODEC_KEY.into(),
        json!({
            "version": STORAGE_PROJECTION_CODEC_VERSION,
            "segmentToolRoundReferences": references,
        }),
    );
    Ok(Value::Object(encoded_projection))
}

fn sort_object_top_level(map: Map<String, Value>) -> Map<String, Value> {
    let mut btree = BTreeMap::new();
    for (k, v) in map {
        btree.insert(k, v);
    }
    let mut out = Map::with_capacity(btree.len());
    for (k, v) in btree {
        out.insert(k, v);
    }
    out
}

pub fn decode_projection_from_storage(projection: &Value) -> RpcResult<Value> {
    let Some(proj_map) = projection.as_object() else {
        return Ok(projection.clone());
    };
    let Some(codec_val) = proj_map.get(STORAGE_PROJECTION_CODEC_KEY) else {
        return Ok(projection.clone());
    };
    if codec_val.is_null() {
        return Ok(projection.clone());
    }
    if !is_projection_shape(projection) {
        return Err(proj_err("projection shape is missing"));
    }
    let Some(codec) = codec_val.as_object() else {
        return Err(proj_err("codec envelope is not an object"));
    };
    let version_ok = codec
        .get("version")
        .and_then(exact_int)
        .is_some_and(|v| v == STORAGE_PROJECTION_CODEC_VERSION);
    if !version_ok {
        return Err(proj_err("unsupported codec version"));
    }
    let segments = proj_map["segments"].as_array().expect("checked array");
    let tool_rounds = proj_map["toolRounds"].as_array().expect("checked array");
    let Some(references) = codec
        .get("segmentToolRoundReferences")
        .and_then(Value::as_array)
    else {
        return Err(proj_err("reference list is invalid"));
    };
    if references.is_empty() || references.len() > segments.len() {
        return Err(proj_err("reference list is invalid"));
    }

    let tool_rounds_by_id = unique_tool_rounds_by_id(tool_rounds);
    let mut decoded_segments = segments.clone();
    let mut referenced_segment_indexes: HashSet<usize> = HashSet::new();
    let mut referenced_tool_call_ids: HashSet<String> = HashSet::new();

    for reference_val in references {
        let Some(reference) = reference_val.as_object() else {
            return Err(proj_err("reference is not an object"));
        };
        let Some(seg_idx_i64) = reference.get("segmentIndex").and_then(exact_int) else {
            return Err(proj_err("segment index is invalid"));
        };
        if seg_idx_i64 < 0 || (seg_idx_i64 as usize) >= segments.len() {
            return Err(proj_err("segment index is invalid"));
        }
        let seg_idx = seg_idx_i64 as usize;
        if !referenced_segment_indexes.insert(seg_idx) {
            return Err(proj_err("segment index is invalid"));
        }

        let Some(tool_call_id) = reference.get("toolCallId").and_then(Value::as_str) else {
            return Err(proj_err("tool-call identity is invalid"));
        };
        if tool_call_id.is_empty() || !referenced_tool_call_ids.insert(tool_call_id.to_owned()) {
            return Err(proj_err("tool-call identity is invalid"));
        }
        let Some(cand_obj) = decoded_segments[seg_idx].as_object() else {
            return Err(proj_err("segment identity does not match reference"));
        };
        if segment_tool_call_id(cand_obj) != tool_call_id {
            return Err(proj_err("segment identity does not match reference"));
        }
        let Some(tool_round) = tool_rounds_by_id.get(tool_call_id) else {
            return Err(proj_err("referenced tool round is absent or ambiguous"));
        };

        let restore_input = reference.get("inputFromToolRound") == Some(&Value::Bool(true));
        let restore_result_content =
            reference.get("resultContentFromToolRound") == Some(&Value::Bool(true));
        if !restore_input && !restore_result_content {
            return Err(proj_err("reference contains no restorable field"));
        }

        let mut decoded_segment = cand_obj.clone();
        if restore_input && !decoded_segment.contains_key("input") {
            let Some(args) = tool_round.get("toolArgs") else {
                return Err(proj_err("referenced tool arguments are absent"));
            };
            decoded_segment.insert("input".into(), args.clone());
        }
        if restore_result_content {
            let Some(Value::Object(res_obj)) = decoded_segment.get("result") else {
                return Err(proj_err("segment result is not an object"));
            };
            let mut decoded_result = res_obj.clone();
            if !decoded_result.contains_key("content") {
                let Some(content) = tool_round.get("toolContent") else {
                    return Err(proj_err("referenced tool result is absent"));
                };
                decoded_result.insert("content".into(), content.clone());
            }
            decoded_segment.insert(
                "result".into(),
                Value::Object(sort_object_top_level(decoded_result)),
            );
        }
        decoded_segments[seg_idx] = Value::Object(sort_object_top_level(decoded_segment));
    }

    let mut decoded_projection = proj_map.clone();
    decoded_projection.shift_remove(STORAGE_PROJECTION_CODEC_KEY);
    decoded_projection.insert("segments".into(), Value::Array(decoded_segments));
    Ok(Value::Object(sort_object_top_level(decoded_projection)))
}

pub fn encode_projection_sequence_for_storage(
    projections: &Value,
    accept_stored: bool,
) -> RpcResult<Vec<Value>> {
    let Some(items) = projections.as_array() else {
        return Err(proj_err("projection sequence is not an array"));
    };
    let mut encoded = Vec::with_capacity(items.len());
    for candidate in items {
        if !candidate.is_object() {
            return Err(proj_err("projection sequence member is not an object"));
        }
        let public = if accept_stored {
            decode_projection_from_storage(candidate)?
        } else {
            candidate.clone()
        };
        encoded.push(encode_projection_for_storage(&public)?);
    }
    Ok(encoded)
}

pub fn decode_projection_sequence_from_storage(projections: &Value) -> RpcResult<Vec<Value>> {
    let Some(items) = projections.as_array() else {
        return Err(proj_err("projection sequence is not an array"));
    };
    let mut decoded = Vec::with_capacity(items.len());
    for candidate in items {
        if !candidate.is_object() {
            return Err(proj_err("projection sequence member is not an object"));
        }
        let val = decode_projection_from_storage(candidate)?;
        if !val.is_object() {
            return Err(proj_err("decoded projection member is not an object"));
        }
        decoded.push(val);
    }
    Ok(decoded)
}

// ── 2. Archived message codec ────────────────────────────────────────────────

fn arch_err(reason: &str) -> RpcError {
    RpcError::new(
        "ArchivedMessageCodecError",
        format!("invalid stored archived-message codec: {reason}"),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct ArchivedMessageLimits {
    pub compression_min_bytes: usize,
    pub max_decoded_bytes: usize,
    pub max_stored_payload_bytes: usize,
}

impl Default for ArchivedMessageLimits {
    fn default() -> Self {
        Self {
            compression_min_bytes: ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES,
            max_decoded_bytes: MAX_FRAME_BYTES,
            max_stored_payload_bytes: MAX_FRAME_BYTES,
        }
    }
}

fn compress_projected_message(message: &Value, limits: ArchivedMessageLimits) -> RpcResult<Value> {
    let obj = message
        .as_object()
        .ok_or_else(|| arch_err("message sequence member is not an object"))?;
    if obj.contains_key(ARCHIVED_MESSAGE_CODEC_KEY) {
        return Err(arch_err("public message uses the reserved codec key"));
    }
    let raw = canonical_json_utf8(message).map_err(|_| arch_err("message is not serializable"))?;
    let raw_bytes = raw.as_bytes();
    if raw_bytes.len() > limits.max_decoded_bytes {
        return Err(arch_err("decoded message exceeds its byte budget"));
    }
    if raw_bytes.len() < limits.compression_min_bytes {
        return Ok(message.clone());
    }
    let compressed =
        zlib_compress_level(raw_bytes, 1).map_err(|_| arch_err("message compression failed"))?;
    let envelope = json!({
        ARCHIVED_MESSAGE_CODEC_KEY: {
            "version": ARCHIVED_MESSAGE_CODEC_VERSION,
            "encoding": ARCHIVED_MESSAGE_ENCODING,
            "decodedBytes": raw_bytes.len(),
            "payload": B64.encode(&compressed),
        }
    });
    let encoded =
        canonical_json_utf8(&envelope).map_err(|_| arch_err("message is not serializable"))?;
    if encoded.len() < raw_bytes.len() {
        Ok(envelope)
    } else {
        Ok(message.clone())
    }
}

fn decode_compressed_message(
    message: &Map<String, Value>,
    limits: ArchivedMessageLimits,
) -> RpcResult<Value> {
    if message.len() != 1 || !message.contains_key(ARCHIVED_MESSAGE_CODEC_KEY) {
        return Err(arch_err("compression envelope has sibling fields"));
    }
    let Some(envelope) = message
        .get(ARCHIVED_MESSAGE_CODEC_KEY)
        .and_then(Value::as_object)
    else {
        return Err(arch_err("compression envelope is not an object"));
    };
    if envelope.len() != 4
        || !envelope.contains_key("version")
        || !envelope.contains_key("encoding")
        || !envelope.contains_key("decodedBytes")
        || !envelope.contains_key("payload")
    {
        return Err(arch_err("compression envelope fields are invalid"));
    }
    let version_ok = envelope
        .get("version")
        .and_then(exact_int)
        .is_some_and(|v| v == ARCHIVED_MESSAGE_CODEC_VERSION);
    if !version_ok {
        return Err(arch_err("compression envelope version is unsupported"));
    }
    if envelope.get("encoding").and_then(Value::as_str) != Some(ARCHIVED_MESSAGE_ENCODING) {
        return Err(arch_err("compression envelope encoding is unsupported"));
    }
    let Some(decoded_bytes_i64) = envelope.get("decodedBytes").and_then(exact_int) else {
        return Err(arch_err("decoded message length is invalid"));
    };
    if decoded_bytes_i64 < limits.compression_min_bytes as i64
        || decoded_bytes_i64 > limits.max_decoded_bytes as i64
    {
        return Err(arch_err("decoded message length is invalid"));
    }
    let decoded_bytes = decoded_bytes_i64 as usize;
    let Some(payload) = envelope.get("payload").and_then(Value::as_str) else {
        return Err(arch_err("compressed message payload is invalid"));
    };
    if payload.is_empty() || payload.len() > limits.max_stored_payload_bytes {
        return Err(arch_err("compressed message payload is invalid"));
    }
    if !payload.is_ascii() {
        return Err(arch_err("compressed message base64 is invalid"));
    }
    let compressed = B64
        .decode(payload.as_bytes())
        .map_err(|_| arch_err("compressed message base64 is invalid"))?;
    if compressed.is_empty() {
        return Err(arch_err("compressed message payload is empty"));
    }
    let raw = zlib_decompress_exact(&compressed, decoded_bytes).map_err(|e| match e {
        ZlibDecodeError::Corrupt => arch_err("compressed message payload is corrupt"),
        ZlibDecodeError::LengthMismatch => arch_err("compressed message length mismatched"),
    })?;
    let decoded: Value =
        serde_json::from_slice(&raw).map_err(|_| arch_err("decoded message JSON is invalid"))?;
    let Some(decoded_obj) = decoded.as_object() else {
        return Err(arch_err("decoded message is not an object"));
    };
    if decoded_obj.contains_key(ARCHIVED_MESSAGE_CODEC_KEY) {
        return Err(arch_err("nested compression envelope is invalid"));
    }
    Ok(decoded)
}

pub fn decode_archived_message_sequence_from_storage(
    messages: &Value,
    limits: ArchivedMessageLimits,
) -> RpcResult<Vec<Value>> {
    let Some(items) = messages.as_array() else {
        return Err(arch_err("message sequence is not an array"));
    };
    let mut decoded_messages = Vec::with_capacity(items.len());
    for candidate in items {
        let Some(cand_obj) = candidate.as_object() else {
            return Err(arch_err("message sequence member is not an object"));
        };
        let projected = if cand_obj.contains_key(ARCHIVED_MESSAGE_CODEC_KEY) {
            decode_compressed_message(cand_obj, limits)?
        } else {
            candidate.clone()
        };
        let decoded = decode_projection_from_storage(&projected)?;
        if !decoded.is_object() {
            return Err(arch_err("decoded message is not an object"));
        }
        decoded_messages.push(decoded);
    }
    Ok(decoded_messages)
}

pub fn encode_archived_message_sequence_with_metrics(
    messages: &Value,
    accept_stored: bool,
    limits: ArchivedMessageLimits,
) -> RpcResult<Value> {
    let public_messages_val = if accept_stored {
        Value::Array(decode_archived_message_sequence_from_storage(
            messages, limits,
        )?)
    } else {
        messages.clone()
    };
    let Some(public_items) = public_messages_val.as_array() else {
        return Err(arch_err("message sequence is not an array"));
    };
    for msg in public_items {
        let Some(obj) = msg.as_object() else {
            return Err(arch_err("message sequence member is not an object"));
        };
        if obj.contains_key(ARCHIVED_MESSAGE_CODEC_KEY) {
            return Err(arch_err("public message uses the reserved codec key"));
        }
    }
    let projected_messages = encode_projection_sequence_for_storage(&public_messages_val, false)?;
    let mut stored_messages = Vec::with_capacity(projected_messages.len());
    for m in &projected_messages {
        stored_messages.push(compress_projected_message(m, limits)?);
    }
    let projection_encoded_messages = projected_messages
        .iter()
        .filter(|m| {
            m.as_object()
                .is_some_and(|o| o.contains_key(STORAGE_PROJECTION_CODEC_KEY))
        })
        .count();
    let compressed_messages = stored_messages
        .iter()
        .filter(|m| {
            m.as_object()
                .is_some_and(|o| o.contains_key(ARCHIVED_MESSAGE_CODEC_KEY))
        })
        .count();
    let projected_json = canonical_json_utf8(&Value::Array(projected_messages))
        .map_err(|_| arch_err("message sequence is not serializable"))?;
    let stored_json = canonical_json_utf8(&Value::Array(stored_messages))
        .map_err(|_| arch_err("message sequence is not serializable"))?;
    Ok(json!({
        "stored_document_b64": B64.encode(stored_json.as_bytes()),
        "projection_encoded_messages": projection_encoded_messages,
        "compressed_messages": compressed_messages,
        "projected_document_bytes": projected_json.len(),
    }))
}

// ── 3. Command receipt codec ─────────────────────────────────────────────────

pub fn command_receipt_key_v2(command_id: &str) -> RpcResult<[u8; 32]> {
    if command_id.is_empty() {
        return Err(RpcError::storage(
            "database_protocol_error",
            "A valid command_id is required",
        ));
    }
    let mut data = Vec::with_capacity(COMMAND_KEY_DOMAIN.len() + command_id.len());
    data.extend_from_slice(COMMAND_KEY_DOMAIN);
    data.extend_from_slice(command_id.as_bytes());
    Ok(sha256_bytes(&data))
}

pub fn command_receipt_identity_v2(
    command_id: &str,
    operation: &str,
    request_digest: &str,
) -> RpcResult<([u8; 32], [u8; 32])> {
    if operation.is_empty() {
        return Err(RpcError::storage(
            "database_protocol_error",
            "A valid receipt operation is required",
        ));
    }
    let digest_vec = hex::decode(request_digest).map_err(|_| {
        RpcError::storage(
            "database_protocol_error",
            "A valid request digest is required",
        )
    })?;
    if digest_vec.len() != 32 {
        return Err(RpcError::storage(
            "database_protocol_error",
            "A valid request digest is required",
        ));
    }
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&digest_vec);
    let key = command_receipt_key_v2(command_id)?;
    Ok((key, digest))
}

pub fn encode_receipt_response(response: &Value, threshold_bytes: usize) -> RpcResult<Vec<u8>> {
    let raw_str = canonical_json_utf8(response).map_err(|_| {
        RpcError::storage(
            "database_protocol_error",
            "Command response is not serializable for a receipt",
        )
    })?;
    let raw = raw_str.into_bytes();
    if raw.len() <= threshold_bytes || raw.len() > u32::MAX as usize {
        return Ok(raw);
    }
    let compressed = zlib_compress_level(&raw, 1).map_err(|_| {
        RpcError::storage(
            "database_protocol_error",
            "Command response is not serializable for a receipt",
        )
    })?;
    let mut encoded = Vec::with_capacity(COMPRESSED_RECEIPT_MAGIC.len() + 4 + compressed.len());
    encoded.extend_from_slice(COMPRESSED_RECEIPT_MAGIC);
    encoded.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    encoded.extend_from_slice(&compressed);
    if encoded.len() < raw.len() {
        Ok(encoded)
    } else {
        Ok(raw)
    }
}

pub fn decode_receipt_response(encoded: &[u8], threshold_bytes: usize) -> RpcResult<Value> {
    if !encoded.starts_with(COMPRESSED_RECEIPT_MAGIC) {
        if encoded.starts_with(RECEIPT_MAGIC_PREFIX) {
            return Err(RpcError::storage(
                "database_integrity",
                "Stored command receipt uses an unsupported codec",
            ));
        }
        return serde_json::from_slice(encoded).map_err(|_| {
            RpcError::storage(
                "database_integrity",
                "Stored command receipt JSON is invalid",
            )
        });
    }
    let header_start = COMPRESSED_RECEIPT_MAGIC.len();
    let payload_start = header_start + 4;
    if encoded.len() <= payload_start {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored compressed receipt is truncated",
        ));
    }
    let decoded_length = u32::from_be_bytes([
        encoded[header_start],
        encoded[header_start + 1],
        encoded[header_start + 2],
        encoded[header_start + 3],
    ]) as usize;
    if decoded_length <= threshold_bytes {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored compressed receipt length is invalid",
        ));
    }
    let raw =
        zlib_decompress_exact(&encoded[payload_start..], decoded_length).map_err(|e| match e {
            ZlibDecodeError::Corrupt => {
                RpcError::storage("database_integrity", "Stored compressed receipt is corrupt")
            }
            ZlibDecodeError::LengthMismatch => RpcError::storage(
                "database_integrity",
                "Stored compressed receipt length mismatched",
            ),
        })?;
    serde_json::from_slice(&raw).map_err(|_| {
        RpcError::storage(
            "database_integrity",
            "Stored command receipt JSON is invalid",
        )
    })
}

pub fn decode_command_receipt_lookup(rows: &[Value], threshold_bytes: usize) -> RpcResult<Value> {
    if rows.is_empty() {
        return Ok(json!({"found": false, "response": null}));
    }
    if rows.len() != 1 {
        return Err(RpcError::storage(
            "database_integrity",
            "Command receipt exists in multiple storage formats",
        ));
    }
    let Some(row) = rows[0].as_object() else {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored command receipt format is invalid",
        ));
    };
    let fmt = row.get("receipt_format").and_then(Value::as_str);
    if !matches!(fmt, Some("legacy") | Some("v2")) {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored command receipt format is invalid",
        ));
    }
    let matches = match row.get("request_matches") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) if n.as_i64() == Some(0) => false,
        Some(Value::Number(n)) if n.as_i64() == Some(1) => true,
        _ => {
            return Err(RpcError::storage(
                "database_integrity",
                "Stored command receipt match is invalid",
            ))
        }
    };
    if !matches {
        return Err(RpcError::storage(
            "database_conflict",
            COMMAND_ID_REUSED_MESSAGE,
        ));
    }
    let raw_bytes = match row.get("response_json_b64").and_then(Value::as_str) {
        Some(b64) => B64.decode(b64.as_bytes()).map_err(|_| {
            RpcError::storage(
                "database_integrity",
                "Stored command receipt has an invalid type",
            )
        })?,
        None => match row.get("response_json").and_then(Value::as_str) {
            Some(s) => s.as_bytes().to_vec(),
            None => {
                return Err(RpcError::storage(
                    "database_integrity",
                    "Stored command receipt has an invalid type",
                ))
            }
        },
    };
    let decoded = decode_receipt_response(&raw_bytes, threshold_bytes)?;
    Ok(json!({"found": true, "response": decoded}))
}

// ── 4. Task-event payload codec ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub struct TaskEventLimits {
    pub compression_min_bytes: usize,
    pub max_decoded_bytes: usize,
    pub max_stored_bytes: usize,
}

impl Default for TaskEventLimits {
    fn default() -> Self {
        Self {
            compression_min_bytes: TASK_EVENT_COMPRESSION_MIN_BYTES,
            max_decoded_bytes: MAX_FRAME_BYTES,
            max_stored_bytes: MAX_FRAME_BYTES,
        }
    }
}

pub fn encode_task_event_payload(
    raw: &[u8],
    limits: TaskEventLimits,
) -> RpcResult<Option<Vec<u8>>> {
    if raw.len() > limits.max_decoded_bytes {
        return Err(RpcError::storage(
            "database_protocol_error",
            "Task event exceeds its decoded byte budget",
        ));
    }
    if raw.len() < limits.compression_min_bytes {
        return Ok(None);
    }
    let compressed = zlib_compress_level(raw, 1).map_err(|_| {
        RpcError::storage("database_protocol_error", "Task event compression failed")
    })?;
    let mut encoded = Vec::with_capacity(COMPRESSED_TASK_EVENT_MAGIC.len() + 4 + compressed.len());
    encoded.extend_from_slice(COMPRESSED_TASK_EVENT_MAGIC);
    encoded.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    encoded.extend_from_slice(&compressed);
    if encoded.len() < raw.len() {
        Ok(Some(encoded))
    } else {
        Ok(None)
    }
}

pub fn task_event_decoded_size(encoded: &[u8], limits: TaskEventLimits) -> RpcResult<usize> {
    if encoded.len() > limits.max_stored_bytes {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored task event exceeds its byte budget",
        ));
    }
    if !encoded.starts_with(COMPRESSED_TASK_EVENT_MAGIC) {
        if encoded.starts_with(TASK_EVENT_MAGIC_PREFIX) {
            return Err(RpcError::storage(
                "database_integrity",
                "Stored task event uses an unsupported codec",
            ));
        }
        return Ok(encoded.len());
    }
    let header_start = COMPRESSED_TASK_EVENT_MAGIC.len();
    let payload_start = header_start + 4;
    if encoded.len() <= payload_start {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored compressed task event is truncated",
        ));
    }
    let decoded_length = u32::from_be_bytes([
        encoded[header_start],
        encoded[header_start + 1],
        encoded[header_start + 2],
        encoded[header_start + 3],
    ]) as usize;
    if decoded_length < limits.compression_min_bytes || decoded_length > limits.max_decoded_bytes {
        return Err(RpcError::storage(
            "database_integrity",
            "Stored compressed task-event length is invalid",
        ));
    }
    Ok(decoded_length)
}

pub fn decode_task_event_payload(encoded: &[u8], limits: TaskEventLimits) -> RpcResult<Vec<u8>> {
    let decoded_length = task_event_decoded_size(encoded, limits)?;
    if !encoded.starts_with(COMPRESSED_TASK_EVENT_MAGIC) {
        return Ok(encoded.to_vec());
    }
    let payload_start = COMPRESSED_TASK_EVENT_MAGIC.len() + 4;
    zlib_decompress_exact(&encoded[payload_start..], decoded_length).map_err(|e| match e {
        ZlibDecodeError::Corrupt => RpcError::storage(
            "database_integrity",
            "Stored compressed task event is corrupt",
        ),
        ZlibDecodeError::LengthMismatch => RpcError::storage(
            "database_integrity",
            "Stored compressed task-event length mismatched",
        ),
    })
}

// ── 5. Task-result field codec ───────────────────────────────────────────────

fn tr_err(reason: &str) -> RpcError {
    RpcError::new(
        "TaskResultFieldCodecError",
        format!("invalid stored task-result field codec: {reason}"),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct TaskResultFieldLimits {
    pub compression_min_bytes: usize,
    pub max_decoded_bytes: usize,
    pub max_stored_payload_bytes: usize,
}

impl Default for TaskResultFieldLimits {
    fn default() -> Self {
        Self {
            compression_min_bytes: TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
            max_decoded_bytes: MAX_FRAME_BYTES,
            max_stored_payload_bytes: MAX_FRAME_BYTES,
        }
    }
}

fn encoded_text_field(text: &str, limits: TaskResultFieldLimits) -> RpcResult<Option<Value>> {
    let source = text.as_bytes();
    if source.len() > limits.max_decoded_bytes {
        return Err(tr_err("decoded field exceeds its byte budget"));
    }
    if source.len() < limits.compression_min_bytes {
        return Ok(None);
    }
    let compressed =
        zlib_compress_level(source, 1).map_err(|_| tr_err("field compression failed"))?;
    let payload = B64.encode(&compressed);
    if payload.len() > limits.max_stored_payload_bytes {
        return Ok(None);
    }
    let envelope = json!({
        TASK_RESULT_FIELD_CODEC_KEY: {
            "version": TASK_RESULT_FIELD_CODEC_VERSION,
            "encoding": TASK_RESULT_FIELD_ENCODING,
            "decodedBytes": source.len(),
            "payload": payload,
        }
    });
    let encoded =
        canonical_json_utf8(&envelope).map_err(|_| tr_err("task result is not serializable"))?;
    if encoded.len() < source.len() {
        Ok(Some(envelope))
    } else {
        Ok(None)
    }
}

fn decoded_text_field(
    candidate: &Map<String, Value>,
    limits: TaskResultFieldLimits,
    decoded_budget_bytes: usize,
    payload_budget_bytes: usize,
) -> RpcResult<(String, usize, usize)> {
    if candidate.len() != 1 || !candidate.contains_key(TASK_RESULT_FIELD_CODEC_KEY) {
        return Err(tr_err("field envelope has sibling fields"));
    }
    let Some(envelope) = candidate
        .get(TASK_RESULT_FIELD_CODEC_KEY)
        .and_then(Value::as_object)
    else {
        return Err(tr_err("field envelope is not an object"));
    };
    if envelope.len() != 4
        || !envelope.contains_key("version")
        || !envelope.contains_key("encoding")
        || !envelope.contains_key("decodedBytes")
        || !envelope.contains_key("payload")
    {
        return Err(tr_err("field envelope fields are invalid"));
    }
    let version_ok = envelope
        .get("version")
        .and_then(exact_int)
        .is_some_and(|v| v == TASK_RESULT_FIELD_CODEC_VERSION);
    if !version_ok {
        return Err(tr_err("field envelope version is unsupported"));
    }
    if envelope.get("encoding").and_then(Value::as_str) != Some(TASK_RESULT_FIELD_ENCODING) {
        return Err(tr_err("field envelope encoding is unsupported"));
    }
    let Some(decoded_bytes_i64) = envelope.get("decodedBytes").and_then(exact_int) else {
        return Err(tr_err("decoded field length is invalid"));
    };
    if decoded_bytes_i64 < limits.compression_min_bytes as i64
        || decoded_bytes_i64 > limits.max_decoded_bytes as i64
    {
        return Err(tr_err("decoded field length is invalid"));
    }
    let decoded_bytes = decoded_bytes_i64 as usize;
    if decoded_bytes > decoded_budget_bytes {
        return Err(tr_err("selected decoded fields exceed their byte budget"));
    }
    let Some(payload) = envelope.get("payload").and_then(Value::as_str) else {
        return Err(tr_err("compressed field payload is invalid"));
    };
    if payload.is_empty() || payload.len() > limits.max_stored_payload_bytes {
        return Err(tr_err("compressed field payload is invalid"));
    }
    if !payload.is_ascii() {
        return Err(tr_err("compressed field base64 is invalid"));
    }
    let payload_bytes = payload.len();
    if payload_bytes > payload_budget_bytes {
        return Err(tr_err("selected stored fields exceed their byte budget"));
    }
    let compressed = B64
        .decode(payload.as_bytes())
        .map_err(|_| tr_err("compressed field base64 is invalid"))?;
    if compressed.is_empty() {
        return Err(tr_err("compressed field payload is empty"));
    }
    let source = zlib_decompress_exact(&compressed, decoded_bytes).map_err(|e| match e {
        ZlibDecodeError::Corrupt => tr_err("compressed field payload is corrupt"),
        ZlibDecodeError::LengthMismatch => tr_err("compressed field length mismatched"),
    })?;
    let text = String::from_utf8(source).map_err(|_| tr_err("decoded field is not UTF-8"))?;
    Ok((text, decoded_bytes, payload_bytes))
}

pub fn decode_task_result_fields_from_storage(
    value: &Value,
    fields: Option<&[String]>,
    limits: TaskResultFieldLimits,
) -> RpcResult<Value> {
    let Some(obj) = value.as_object() else {
        return Ok(value.clone());
    };
    let valid_fields: HashSet<&str> = TASK_RESULT_COMPRESSIBLE_FIELDS.iter().copied().collect();
    let selected: HashSet<&str> = match fields {
        None => valid_fields.clone(),
        Some(list) => {
            let mut unknown: Vec<&str> = list
                .iter()
                .map(String::as_str)
                .filter(|f| !valid_fields.contains(f))
                .collect();
            if !unknown.is_empty() {
                unknown.sort();
                unknown.dedup();
                return Err(RpcError::value(format!(
                    "unknown task-result codec fields: {}",
                    unknown.join(", ")
                )));
            }
            list.iter().map(String::as_str).collect()
        }
    };
    let mut decoded: Option<Map<String, Value>> = None;
    let mut decoded_bytes = 0usize;
    let mut payload_bytes = 0usize;
    for &field in TASK_RESULT_COMPRESSIBLE_FIELDS {
        if !selected.contains(field) {
            continue;
        }
        let Some(Value::Object(cand_obj)) = obj.get(field) else {
            continue;
        };
        if !cand_obj.contains_key(TASK_RESULT_FIELD_CODEC_KEY) {
            continue;
        }
        let target = decoded.get_or_insert_with(|| obj.clone());
        let (hydrated, decoded_size, payload_size) = decoded_text_field(
            cand_obj,
            limits,
            limits.max_decoded_bytes.saturating_sub(decoded_bytes),
            limits
                .max_stored_payload_bytes
                .saturating_sub(payload_bytes),
        )?;
        target.insert(field.into(), Value::String(hydrated));
        decoded_bytes += decoded_size;
        payload_bytes += payload_size;
    }
    Ok(match decoded {
        Some(m) => Value::Object(m),
        None => value.clone(),
    })
}

pub fn encode_task_result_fields_for_storage(
    value: &Value,
    accept_stored: bool,
    limits: TaskResultFieldLimits,
) -> RpcResult<Value> {
    let public_value = if accept_stored {
        decode_task_result_fields_from_storage(value, None, limits)?
    } else {
        value.clone()
    };
    let Some(obj) = public_value.as_object() else {
        let storage_val = encode_projection_for_storage(&public_value)?;
        let doc = canonical_json_utf8(&storage_val)
            .map_err(|_| tr_err("task result is not serializable"))?;
        return Ok(json!({
            "stored_value": public_value,
            "stored_document_b64": B64.encode(doc.as_bytes()),
            "compressed_fields": [],
        }));
    };
    let mut stored_map = obj.clone();
    let mut compressed_fields: Vec<String> = Vec::new();
    for &field in TASK_RESULT_COMPRESSIBLE_FIELDS {
        let Some(candidate) = obj.get(field) else {
            continue;
        };
        if let Some(cand_obj) = candidate.as_object() {
            if cand_obj.contains_key(TASK_RESULT_FIELD_CODEC_KEY) {
                return Err(tr_err("public field uses the reserved codec key"));
            }
        }
        let Some(text) = candidate.as_str() else {
            continue;
        };
        if let Some(encoded) = encoded_text_field(text, limits)? {
            stored_map.insert(field.into(), encoded);
            compressed_fields.push(field.to_owned());
        }
    }
    let stored_value = Value::Object(stored_map);
    let storage_val = encode_projection_for_storage(&stored_value)?;
    let doc =
        canonical_json_utf8(&storage_val).map_err(|_| tr_err("task result is not serializable"))?;
    Ok(json!({
        "stored_value": stored_value,
        "stored_document_b64": B64.encode(doc.as_bytes()),
        "compressed_fields": compressed_fields,
    }))
}

// ── 6. Migration helpers in codecs.py ────────────────────────────────────────

fn nonneg_int(value: Option<&Value>, field: &str) -> RpcResult<i64> {
    match value.and_then(exact_int) {
        Some(n) if n >= 0 => Ok(n),
        _ => Err(RpcError::storage(
            "database_integrity",
            format!("Turn {field} must be a nonnegative integer"),
        )),
    }
}

pub fn projection_head_state(row: &Value) -> RpcResult<Value> {
    let obj = row.as_object().ok_or_else(|| {
        RpcError::storage(
            "database_integrity",
            "Turn row is missing projection_revision",
        )
    })?;
    let checkpoint_revision = match obj.get("projection_checkpoint_revision") {
        None | Some(Value::Null) => None,
        Some(v) => Some(nonneg_int(Some(v), "projection checkpoint revision")?),
    };
    let materialized_revision = match obj.get("projection_materialized_revision") {
        None | Some(Value::Null) => None,
        Some(v) => Some(nonneg_int(Some(v), "projection materialized revision")?),
    };
    let patch_count = match obj.get("projection_patch_count") {
        None => 0,
        Some(v) => nonneg_int(Some(v), "projection patch count")?,
    };
    let patch_bytes = match obj.get("projection_patch_bytes") {
        None => 0,
        Some(v) => nonneg_int(Some(v), "projection patch bytes")?,
    };
    if materialized_revision.is_none() {
        if patch_count != 0 || patch_bytes != 0 {
            return Err(RpcError::storage(
                "database_integrity",
                "Materialized Turn has residual projection patch metadata",
            ));
        }
    } else if !(1..=PROJECTION_HEAD_MAX_PATCHES).contains(&patch_count)
        || !(1..=PROJECTION_HEAD_MAX_PATCH_BYTES).contains(&patch_bytes)
    {
        return Err(RpcError::storage(
            "database_integrity",
            "Turn projection patch head exceeds its budget",
        ));
    }
    if let Some(ckpt_rev) = checkpoint_revision {
        let Some(raw_rev) = obj.get("projection_revision") else {
            return Err(RpcError::storage(
                "database_integrity",
                "Turn row is missing projection_revision",
            ));
        };
        let current_revision = nonneg_int(Some(raw_rev), "projection revision")?;
        let expected = materialized_revision.unwrap_or(current_revision);
        if ckpt_rev != expected {
            return Err(RpcError::storage(
                "database_integrity",
                "Turn projection checkpoint revision is inconsistent",
            ));
        }
    }
    Ok(json!({
        "materialized_revision": materialized_revision,
        "patch_count": patch_count,
        "patch_bytes": patch_bytes,
        "checkpoint_revision": checkpoint_revision,
    }))
}

pub fn conversation_change_envelope(payload: &Value) -> RpcResult<Value> {
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sync_sequence = payload.get("sync_sequence").cloned().unwrap_or(json!(0));
    let change_type = payload
        .get("change_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let occurred_at = payload.get("occurred_at").cloned().unwrap_or(json!(0));
    let body = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut event = Map::new();
    event.insert(
        "contract".into(),
        Value::String(CONVERSATION_SYNC_EVENT_CONTRACT.into()),
    );
    event.insert("type".into(), Value::String(change_type.into()));
    event.insert(
        "conversationId".into(),
        Value::String(conversation_id.into()),
    );
    event.insert("syncSeq".into(), sync_sequence);
    event.insert("occurredAt".into(), occurred_at);
    event.insert("payload".into(), Value::Object(body));
    if !turn_id.is_empty() {
        event.insert("turnId".into(), Value::String(turn_id.into()));
    }
    if !attempt_id.is_empty() {
        event.insert("attemptId".into(), Value::String(attempt_id.into()));
    }
    Ok(Value::Object(event))
}

pub fn tool_result_content_digest(
    content: &str,
    encoded: &[u8],
    media_type: &str,
    query_media_type: &str,
) -> String {
    if media_type == query_media_type {
        if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(content) {
            if map.contains_key("resultId") {
                map.shift_remove("resultId");
                if let Ok(canonical) = canonical_json_utf8(&Value::Object(map)) {
                    return sha256_hex(canonical.as_bytes());
                }
            }
        }
    }
    sha256_hex(encoded)
}

pub fn load_json_document_value(decoded: &Value) -> RpcResult<Value> {
    decode_projection_from_storage(decoded).map_err(|_| {
        RpcError::storage(
            "database_integrity",
            "Stored turn projection encoding is invalid",
        )
    })
}

pub fn load_record_value_decoded(namespace: &str, decoded: &Value) -> RpcResult<Value> {
    let val = load_json_document_value(decoded)?;
    if namespace == "task_results" {
        decode_task_result_fields_from_storage(&val, None, TaskResultFieldLimits::default())
            .map_err(|_| {
                RpcError::storage(
                    "database_integrity",
                    "Stored task result field encoding is invalid",
                )
            })
    } else {
        Ok(val)
    }
}

// ── RPC dispatch ─────────────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "codecs.projection.encode" => {
            let value = payload.get("projection").unwrap_or(&Value::Null);
            encode_projection_for_storage(value)
        }
        "codecs.projection.decode" => {
            let value = payload.get("projection").unwrap_or(&Value::Null);
            decode_projection_from_storage(value)
        }
        "codecs.projection.encode_sequence" => {
            let value = payload.get("projections").unwrap_or(&Value::Null);
            let accept_stored = payload
                .get("accept_stored")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Array(encode_projection_sequence_for_storage(
                value,
                accept_stored,
            )?))
        }
        "codecs.projection.decode_sequence" => {
            let value = payload.get("projections").unwrap_or(&Value::Null);
            Ok(Value::Array(decode_projection_sequence_from_storage(
                value,
            )?))
        }
        "codecs.projection.hydration_upper_bound" => {
            if let Some(raw_b64) = payload.get("raw_b64").and_then(Value::as_str) {
                let raw = B64
                    .decode(raw_b64.as_bytes())
                    .map_err(|_| proj_err("stored projection is not serializable"))?;
                let has_codec = raw
                    .windows(STORAGE_PROJECTION_CODEC_KEY.len())
                    .any(|w| w == STORAGE_PROJECTION_CODEC_KEY.as_bytes());
                let ratio = if has_codec {
                    STORAGE_PROJECTION_MAX_HYDRATION_RATIO
                } else {
                    1
                };
                return Ok(json!(raw.len() * ratio));
            }
            let value = payload.get("value").unwrap_or(&Value::Null);
            if value.is_null() {
                return Ok(json!(0));
            }
            let encoded = canonical_json_utf8(value)
                .map_err(|_| proj_err("stored projection is not serializable"))?;
            let has_codec = value
                .as_object()
                .is_some_and(|o| o.contains_key(STORAGE_PROJECTION_CODEC_KEY));
            let ratio = if has_codec {
                STORAGE_PROJECTION_MAX_HYDRATION_RATIO
            } else {
                1
            };
            Ok(json!(encoded.len() * ratio))
        }
        "codecs.archived_message.encode" => {
            let messages = payload.get("messages").unwrap_or(&Value::Null);
            let accept_stored = payload
                .get("accept_stored")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limits = ArchivedMessageLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_payload_bytes: opt_usize(
                    payload,
                    "max_stored_payload_bytes",
                    MAX_FRAME_BYTES,
                ),
            };
            encode_archived_message_sequence_with_metrics(messages, accept_stored, limits)
        }
        "codecs.archived_message.decode" => {
            let messages = payload.get("messages").unwrap_or(&Value::Null);
            let limits = ArchivedMessageLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_payload_bytes: opt_usize(
                    payload,
                    "max_stored_payload_bytes",
                    MAX_FRAME_BYTES,
                ),
            };
            Ok(Value::Array(decode_archived_message_sequence_from_storage(
                messages, limits,
            )?))
        }
        "codecs.receipt.key_v2" => {
            let Some(command_id) = payload.get("command_id").and_then(Value::as_str) else {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "A valid command_id is required",
                ));
            };
            let key = command_receipt_key_v2(command_id)?;
            Ok(json!({"key_hex": hex::encode(key)}))
        }
        "codecs.receipt.identity_v2" => {
            let Some(command_id) = payload.get("command_id").and_then(Value::as_str) else {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "A valid command_id is required",
                ));
            };
            let Some(operation) = payload.get("operation").and_then(Value::as_str) else {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "A valid receipt operation is required",
                ));
            };
            let Some(request_digest) = payload.get("request_digest").and_then(Value::as_str) else {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "A valid request digest is required",
                ));
            };
            let (key, digest) = command_receipt_identity_v2(command_id, operation, request_digest)?;
            Ok(json!({
                "key_hex": hex::encode(key),
                "digest_hex": hex::encode(digest),
            }))
        }
        "codecs.receipt.encode" => {
            let response = payload.get("response").unwrap_or(&Value::Null);
            let threshold = opt_usize(payload, "threshold_bytes", 16 * 1024);
            let encoded = encode_receipt_response(response, threshold)?;
            Ok(json!({"bytes_b64": B64.encode(&encoded)}))
        }
        "codecs.receipt.decode" => {
            let threshold = opt_usize(payload, "threshold_bytes", 16 * 1024);
            let raw_b64 = payload
                .get("bytes_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::storage(
                        "database_integrity",
                        "Stored command receipt has an invalid type",
                    )
                })?;
            let encoded = B64.decode(raw_b64.as_bytes()).map_err(|_| {
                RpcError::storage(
                    "database_integrity",
                    "Stored command receipt has an invalid type",
                )
            })?;
            decode_receipt_response(&encoded, threshold)
        }
        "codecs.receipt.decode_lookup" => {
            let threshold = opt_usize(payload, "threshold_bytes", 16 * 1024);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            decode_command_receipt_lookup(rows, threshold)
        }
        "codecs.task_event.encode" => {
            let raw_b64 = payload
                .get("bytes_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::storage(
                        "database_protocol_error",
                        "Task event encoding requires JSON bytes",
                    )
                })?;
            let raw = B64.decode(raw_b64.as_bytes()).map_err(|_| {
                RpcError::storage(
                    "database_protocol_error",
                    "Task event encoding requires JSON bytes",
                )
            })?;
            let limits = TaskEventLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    TASK_EVENT_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_bytes: opt_usize(payload, "max_stored_bytes", MAX_FRAME_BYTES),
            };
            match encode_task_event_payload(&raw, limits)? {
                None => Ok(json!({"unchanged": true})),
                Some(encoded) => Ok(json!({"unchanged": false, "bytes_b64": B64.encode(&encoded)})),
            }
        }
        "codecs.task_event.decoded_size" => {
            let raw_b64 = payload
                .get("bytes_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::storage(
                        "database_integrity",
                        "Stored task event has an invalid payload type",
                    )
                })?;
            let encoded = B64.decode(raw_b64.as_bytes()).map_err(|_| {
                RpcError::storage(
                    "database_integrity",
                    "Stored task event has an invalid payload type",
                )
            })?;
            let limits = TaskEventLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    TASK_EVENT_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_bytes: opt_usize(payload, "max_stored_bytes", MAX_FRAME_BYTES),
            };
            Ok(json!(task_event_decoded_size(&encoded, limits)?))
        }
        "codecs.task_event.decode" => {
            let raw_b64 = payload
                .get("bytes_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::storage(
                        "database_integrity",
                        "Stored task event has an invalid payload type",
                    )
                })?;
            let encoded = B64.decode(raw_b64.as_bytes()).map_err(|_| {
                RpcError::storage(
                    "database_integrity",
                    "Stored task event has an invalid payload type",
                )
            })?;
            let limits = TaskEventLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    TASK_EVENT_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_bytes: opt_usize(payload, "max_stored_bytes", MAX_FRAME_BYTES),
            };
            let raw = decode_task_event_payload(&encoded, limits)?;
            Ok(json!({"bytes_b64": B64.encode(&raw)}))
        }
        "codecs.task_result_field.encode" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let accept_stored = payload
                .get("accept_stored")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limits = TaskResultFieldLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_payload_bytes: opt_usize(
                    payload,
                    "max_stored_payload_bytes",
                    MAX_FRAME_BYTES,
                ),
            };
            encode_task_result_fields_for_storage(value, accept_stored, limits)
        }
        "codecs.task_result_field.decode" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let fields: Option<Vec<String>> = payload.get("fields").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
            });
            let limits = TaskResultFieldLimits {
                compression_min_bytes: opt_usize(
                    payload,
                    "compression_min_bytes",
                    TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
                ),
                max_decoded_bytes: opt_usize(payload, "max_decoded_bytes", MAX_FRAME_BYTES),
                max_stored_payload_bytes: opt_usize(
                    payload,
                    "max_stored_payload_bytes",
                    MAX_FRAME_BYTES,
                ),
            };
            decode_task_result_fields_from_storage(value, fields.as_deref(), limits)
        }
        "codecs.projection_head_state" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            projection_head_state(row)
        }
        "codecs.conversation_change_envelope" => conversation_change_envelope(payload),
        "codecs.tool_result_content_digest" => {
            let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
            let encoded_b64 = payload
                .get("encoded_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let encoded = B64.decode(encoded_b64.as_bytes()).unwrap_or_default();
            let media_type = payload
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let query_media_type = payload
                .get("query_media_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(tool_result_content_digest(
                content,
                &encoded,
                media_type,
                query_media_type,
            )))
        }
        "codecs.load_json_document" => {
            if let Some(raw_b64) = payload.get("raw_b64").and_then(Value::as_str) {
                let raw = B64
                    .decode(raw_b64.as_bytes())
                    .map_err(|_| RpcError::value("invalid base64"))?;
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| RpcError::value(format!("invalid json document: {e}")))?;
                return load_json_document_value(&parsed);
            }
            let value = payload.get("value").unwrap_or(&Value::Null);
            load_json_document_value(value)
        }
        "codecs.load_record_value" => {
            let namespace = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parsed = if let Some(raw_b64) = payload.get("raw_b64").and_then(Value::as_str) {
                let raw = B64
                    .decode(raw_b64.as_bytes())
                    .map_err(|_| RpcError::value("invalid base64"))?;
                serde_json::from_slice::<Value>(&raw)
                    .map_err(|e| RpcError::value(format!("invalid json document: {e}")))?
            } else {
                payload.get("value").cloned().unwrap_or(Value::Null)
            };
            load_record_value_decoded(namespace, &parsed)
        }
        _ => Err(RpcError::value(format!("unknown codecs op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_roundtrip_deduplicates_and_restores() {
        let proj = json!({
            "segments": [{
                "id": "tc-1",
                "input": {"path": "a.txt"},
                "result": {"content": "hello", "ok": true}
            }],
            "toolRounds": [{
                "toolCallId": "tc-1",
                "toolArgs": {"path": "a.txt"},
                "toolContent": "hello"
            }]
        });
        let encoded = encode_projection_for_storage(&proj).unwrap();
        assert!(encoded.get(STORAGE_PROJECTION_CODEC_KEY).is_some());
        let decoded = decode_projection_from_storage(&encoded).unwrap();
        assert_eq!(
            canonical_json_utf8(&decoded).unwrap(),
            canonical_json_utf8(&proj).unwrap()
        );
    }

    #[test]
    fn archived_message_roundtrip_compresses_large_message() {
        let big = "hello world ".repeat(10_000);
        let msgs = json!([{"role": "assistant", "content": big}]);
        let enc = encode_archived_message_sequence_with_metrics(
            &msgs,
            false,
            ArchivedMessageLimits::default(),
        )
        .unwrap();
        assert_eq!(enc["compressed_messages"], 1);
        let raw = B64
            .decode(enc["stored_document_b64"].as_str().unwrap())
            .unwrap();
        let stored: Value = serde_json::from_slice(&raw).unwrap();
        let dec = decode_archived_message_sequence_from_storage(
            &stored,
            ArchivedMessageLimits::default(),
        )
        .unwrap();
        assert_eq!(Value::Array(dec), msgs);
    }

    #[test]
    fn task_event_zlib_roundtrip_and_size_preflight() {
        let raw = format!("{{\"content\":\"{}\"}}", "compressible ".repeat(10_000)).into_bytes();
        let limits = TaskEventLimits::default();
        let encoded = encode_task_event_payload(&raw, limits).unwrap().unwrap();
        assert!(encoded.starts_with(COMPRESSED_TASK_EVENT_MAGIC));
        assert_eq!(
            task_event_decoded_size(&encoded, limits).unwrap(),
            raw.len()
        );
        assert_eq!(decode_task_event_payload(&encoded, limits).unwrap(), raw);
    }

    #[test]
    fn receipt_key_and_roundtrip() {
        let key = command_receipt_key_v2("cmd-1").unwrap();
        assert_eq!(key.len(), 32);
        let big = json!({"payload": "abcde ".repeat(10_000)});
        let encoded = encode_receipt_response(&big, 1024).unwrap();
        assert!(encoded.starts_with(COMPRESSED_RECEIPT_MAGIC));
        let decoded = decode_receipt_response(&encoded, 1024).unwrap();
        assert_eq!(decoded, big);
    }

    #[test]
    fn canonical_ascii_escapes_unicode_and_surrogates() {
        let v = json!({"b": "你好🚀", "a": 1});
        let ascii = canonical_json_ascii(&v).unwrap();
        assert_eq!(ascii, r#"{"a":1,"b":"\u4f60\u597d\ud83d\ude80"}"#);
    }
}
