#![forbid(unsafe_code)]
//! Pure-Rust storage.v2 wire validation, checksum, auth derivation, framing, and MessagePack codec.

use crate::error::{RpcError, RpcResult};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: u64 = 2;
pub const KIND_HELLO: u64 = 1;
pub const KIND_REQUEST: u64 = 2;
pub const KIND_RESPONSE: u64 = 3;
pub const KIND_BLOB_CHUNK: u64 = 4;
pub const KIND_RESPONSE_CHUNK: u64 = 5;

pub const FIELD_KIND: u64 = 0;
pub const FIELD_PROTOCOL_VERSION: u64 = 1;
pub const FIELD_CORRELATION_ID: u64 = 2;
pub const FIELD_SCHEMA_ID: u64 = 7;
pub const FIELD_PAYLOAD: u64 = 9;
pub const FIELD_STATUS: u64 = 10;
pub const FIELD_ERROR_CODE: u64 = 11;
pub const FIELD_ERROR_MESSAGE: u64 = 12;
pub const FIELD_RETRYABLE: u64 = 13;
pub const FIELD_STREAM_ID: u64 = 14;
pub const FIELD_CHUNK_INDEX: u64 = 15;
pub const FIELD_FINAL: u64 = 16;

pub const MAX_FRAME_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BLOB_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_OPERATION_BYTES: usize = 128;
pub const MAX_COMMAND_ID_BYTES: usize = 256;
pub const MAX_COMMIT_NOTICE_KEYS: usize = 1024;
pub const COMMITTED_EVENTS_CONTRACT: &str = "storage.committed-events/v1";
const AUTH_TOKEN_DOMAIN: &[u8] = b"tofu.storage.v2.auth-token\0";

const RESPONSE_CHUNK_FIELDS: [u64; 8] = [
    FIELD_KIND,
    FIELD_PROTOCOL_VERSION,
    FIELD_CORRELATION_ID,
    FIELD_SCHEMA_ID,
    FIELD_PAYLOAD,
    FIELD_STREAM_ID,
    FIELD_CHUNK_INDEX,
    FIELD_FINAL,
];

const RESPONSE_FIELDS: [u64; 9] = [
    FIELD_KIND,
    FIELD_PROTOCOL_VERSION,
    FIELD_CORRELATION_ID,
    FIELD_SCHEMA_ID,
    FIELD_PAYLOAD,
    FIELD_STATUS,
    FIELD_ERROR_CODE,
    FIELD_ERROR_MESSAGE,
    FIELD_RETRYABLE,
];

fn protocol_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("StorageV2ProtocolError", msg)
}

fn storage_v2_error(status: i64, code: String, message: String, retryable: bool) -> RpcError {
    let summary = format!("storage.v2 {status} {code}: {message}");
    RpcError::custom("StorageV2Error", summary).with_details(json!({
        "status": status,
        "code": code,
        "message": message,
        "retryable": retryable,
    }))
}

fn decode_b64_field(payload: &Value, key: &str) -> RpcResult<Vec<u8>> {
    let text = payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing base64 string field {key}")))?;
    B64.decode(text)
        .map_err(|err| RpcError::value_error(format!("invalid base64 in {key}: {err}")))
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn strict_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn strict_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn parse_field_ids(payload: &Value) -> Option<Vec<u64>> {
    let arr = payload.get("field_ids")?.as_array()?;
    let mut ids = Vec::with_capacity(arr.len());
    for item in arr {
        ids.push(strict_u64(item)?);
    }
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

pub fn op_crc32c(payload: &Value) -> RpcResult<Value> {
    let data = decode_b64_field(payload, "data_b64")?;
    let seed = match payload.get("crc") {
        None | Some(Value::Null) => 0u32,
        Some(v) => {
            let n = strict_u64(v)
                .ok_or_else(|| RpcError::value_error("crc must be a non-negative u32"))?;
            u32::try_from(n).map_err(|_| RpcError::value_error("crc exceeds u32"))?
        }
    };
    let result = crc32c::crc32c_append(seed, &data);
    Ok(json!({ "crc": result }))
}

fn derive_auth_token_bytes(secret: &[u8]) -> RpcResult<[u8; 32]> {
    if !(32..=256).contains(&secret.len()) {
        return Err(RpcError::value_error(
            "storage.v2 secret must contain 32..256 bytes",
        ));
    }
    let mut hasher = Sha256::new();
    hasher.update(AUTH_TOKEN_DOMAIN);
    hasher.update(secret);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

pub fn op_derive_auth_token(payload: &Value) -> RpcResult<Value> {
    let secret = decode_b64_field(payload, "secret_b64")?;
    let token = derive_auth_token_bytes(&secret)?;
    Ok(json!({
        "token_b64": B64.encode(token),
        "token_hex": hex::encode(token),
    }))
}

pub fn op_admit_request_text(payload: &Value) -> RpcResult<Value> {
    let max_op = payload
        .get("max_operation_bytes")
        .and_then(strict_u64)
        .map(|v| v as usize)
        .unwrap_or(MAX_OPERATION_BYTES);
    let max_cmd = payload
        .get("max_command_id_bytes")
        .and_then(strict_u64)
        .map(|v| v as usize)
        .unwrap_or(MAX_COMMAND_ID_BYTES);

    let operation = payload
        .get("operation")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("invalid storage.v2 operation"))?;
    let op_bytes = operation.as_bytes();
    if op_bytes.is_empty() || op_bytes.len() > max_op || op_bytes.contains(&0) {
        return Err(RpcError::value_error("invalid storage.v2 operation"));
    }

    match payload.get("command_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(command_id)) => {
            let cmd_bytes = command_id.as_bytes();
            if cmd_bytes.is_empty() || cmd_bytes.len() > max_cmd || cmd_bytes.contains(&0) {
                return Err(RpcError::value_error("invalid storage.v2 command ID"));
            }
        }
        Some(_) => {
            return Err(RpcError::value_error("invalid storage.v2 command ID"));
        }
    }

    Ok(json!({ "ok": true }))
}

pub fn op_validate_hello_args(payload: &Value) -> RpcResult<Value> {
    let owner_id = payload
        .get("owner_id")
        .and_then(strict_u64)
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            RpcError::value_error("storage.v2 owner/tenant IDs must be positive uint64 integers")
        })?;

    let tenant_id = match payload.get("tenant_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let tid = strict_u64(v).filter(|&n| n > 0).ok_or_else(|| {
                RpcError::value_error(
                    "storage.v2 owner/tenant IDs must be positive uint64 integers",
                )
            })?;
            Some(tid)
        }
    };

    let token_b64 = if let Some(secret_val) = payload.get("secret_b64") {
        if secret_val.is_null() {
            None
        } else {
            let secret = decode_b64_field(payload, "secret_b64")?;
            let token = derive_auth_token_bytes(&secret)?;
            Some(B64.encode(token))
        }
    } else {
        None
    };

    let raw_schemas = payload
        .get("schema_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("storage.v2 requires positive schema IDs"))?;
    let mut schemas = Vec::with_capacity(raw_schemas.len());
    for item in raw_schemas {
        let Some(v) = strict_u64(item) else {
            return Err(RpcError::value_error(
                "storage.v2 requires positive schema IDs",
            ));
        };
        if v == 0 || v > u32::MAX as u64 {
            return Err(RpcError::value_error(
                "storage.v2 requires positive schema IDs",
            ));
        }
        schemas.push(v as u32);
    }
    schemas.sort_unstable();
    schemas.dedup();
    if schemas.is_empty() {
        return Err(RpcError::value_error(
            "storage.v2 requires positive schema IDs",
        ));
    }

    let mut out = json!({
        "owner_id": owner_id,
        "tenant_id": tenant_id,
        "schemas": schemas,
    });
    if let Some(tok) = token_b64 {
        out["token_b64"] = Value::String(tok);
    }
    Ok(out)
}

pub fn op_validate_hello_ack(payload: &Value) -> RpcResult<Value> {
    let kind_ok = payload
        .get("kind")
        .and_then(strict_u64)
        .is_some_and(|k| k == KIND_RESPONSE);
    let corr_ok = match (
        payload.get("correlation_b64").and_then(Value::as_str),
        payload
            .get("expected_correlation_b64")
            .and_then(Value::as_str),
    ) {
        (Some(got), Some(expected)) => got == expected,
        _ => false,
    };
    if !kind_ok || !corr_ok {
        return Err(protocol_error("storage.v2 hello acknowledgement mismatch"));
    }

    let status = payload.get("status").and_then(strict_i64).unwrap_or(-1);
    if status != 0 {
        let code = payload
            .get("error_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let message = payload
            .get("error_message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let retryable = json_truthy(payload.get("retryable"));
        return Err(storage_v2_error(status, code, message, retryable));
    }

    let offered: Vec<u64> = payload
        .get("offered_schemas")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(strict_u64).collect())
        .unwrap_or_default();

    let selected = payload
        .get("schema_id")
        .and_then(strict_u64)
        .filter(|id| offered.contains(id))
        .ok_or_else(|| protocol_error("storage.v2 hello selected an unoffered schema"))?;

    Ok(json!({ "schema_id": selected }))
}

pub fn op_validate_commit_envelope(payload: &Value) -> RpcResult<Value> {
    let contract = payload
        .get("contract")
        .and_then(Value::as_str)
        .unwrap_or(COMMITTED_EVENTS_CONTRACT);
    let max_keys = payload
        .get("max_keys")
        .and_then(strict_u64)
        .map(|v| v as usize)
        .unwrap_or(MAX_COMMIT_NOTICE_KEYS);

    let Some(envelope) = payload.get("envelope") else {
        return Err(RpcError::value_error("missing envelope"));
    };
    let Some(obj) = envelope.as_object() else {
        return Ok(json!({ "wrapped": false, "value": envelope }));
    };
    if !obj.contains_key("_storageCommitContract") {
        return Ok(json!({ "wrapped": false, "value": envelope }));
    }

    let contract_matches = obj
        .get("_storageCommitContract")
        .and_then(Value::as_str)
        .is_some_and(|c| c == contract);
    let has_value = obj.contains_key("value");
    let events_valid = obj
        .get("events")
        .and_then(Value::as_array)
        .is_some_and(|events| events.len() <= max_keys && events.iter().all(Value::is_object));

    if !contract_matches || !has_value || !events_valid {
        return Err(protocol_error("Malformed committed-event envelope"));
    }

    Ok(json!({
        "wrapped": true,
        "value": obj["value"],
    }))
}

fn check_common_response_headers(payload: &Value) -> RpcResult<u64> {
    let corr_ok = match (
        payload.get("correlation_b64").and_then(Value::as_str),
        payload
            .get("expected_correlation_b64")
            .and_then(Value::as_str),
    ) {
        (Some(got), Some(expected)) => got == expected,
        _ => false,
    };
    if !corr_ok {
        return Err(protocol_error("storage.v2 response correlation mismatch"));
    }

    let expected_schema = payload
        .get("expected_schema_id")
        .and_then(strict_u64)
        .ok_or_else(|| RpcError::value_error("missing expected_schema_id"))?;
    let schema_id = match payload.get("schema_id") {
        None | Some(Value::Null) => 0,
        Some(v) => {
            strict_u64(v).ok_or_else(|| protocol_error("storage.v2 response schema mismatch"))?
        }
    };
    if schema_id != expected_schema {
        return Err(protocol_error("storage.v2 response schema mismatch"));
    }
    Ok(schema_id)
}

pub fn op_validate_response_chunk(payload: &Value) -> RpcResult<Value> {
    let _schema_id = check_common_response_headers(payload)?;

    let field_ids = parse_field_ids(payload)
        .ok_or_else(|| protocol_error("invalid storage.v2 response chunk fields"))?;
    let proto_ok = payload
        .get("protocol_version")
        .and_then(strict_u64)
        .is_some_and(|v| v == PROTOCOL_VERSION);
    if field_ids.as_slice() != RESPONSE_CHUNK_FIELDS || !proto_ok {
        return Err(protocol_error("invalid storage.v2 response chunk fields"));
    }

    let response_final = payload
        .get("response_final")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chunk_is_bytes = payload
        .get("chunk_is_bytes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chunk_len = payload
        .get("chunk_len")
        .and_then(strict_u64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let stream_id_is_bytes = payload
        .get("stream_id_is_bytes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stream_id_b64 = payload.get("stream_id_b64").and_then(Value::as_str);
    let stream_id_bytes = stream_id_b64.and_then(|s| B64.decode(s).ok());
    let expected_chunks = payload
        .get("expected_chunk_index")
        .and_then(strict_u64)
        .ok_or_else(|| RpcError::value_error("missing expected_chunk_index"))?;
    let chunk_index = payload
        .get("chunk_index")
        .and_then(strict_i64)
        .unwrap_or(-1);

    let stream_id_valid = stream_id_is_bytes
        && stream_id_bytes
            .as_ref()
            .is_some_and(|b| b.len() == 16 && b.iter().any(|&x| x != 0));

    if response_final
        || !chunk_is_bytes
        || chunk_len == 0
        || chunk_len > MAX_BLOB_CHUNK_BYTES
        || !stream_id_valid
        || chunk_index < 0
        || (chunk_index as u64) != expected_chunks
    {
        return Err(protocol_error("invalid storage.v2 response chunk sequence"));
    }

    let stream_b64 = stream_id_b64.unwrap_or_default();
    if let Some(expected_stream) = payload
        .get("expected_stream_id_b64")
        .and_then(Value::as_str)
    {
        if expected_stream != stream_b64 {
            return Err(protocol_error(
                "storage.v2 response stream identity changed",
            ));
        }
    }

    let final_flag = json_truthy(payload.get("final"));
    Ok(json!({
        "stream_id_b64": stream_b64,
        "next_chunk_index": expected_chunks + 1,
        "final": final_flag,
    }))
}

pub fn op_validate_response_frame(payload: &Value) -> RpcResult<Value> {
    let schema_id = check_common_response_headers(payload)?;

    let kind_ok = payload
        .get("kind")
        .and_then(strict_u64)
        .is_some_and(|k| k == KIND_RESPONSE);
    if !kind_ok {
        return Err(protocol_error(
            "storage.v2 request answered by non-response",
        ));
    }

    let field_ids = parse_field_ids(payload)
        .ok_or_else(|| protocol_error("invalid storage.v2 response fields"))?;
    let proto_ok = payload
        .get("protocol_version")
        .and_then(strict_u64)
        .is_some_and(|v| v == PROTOCOL_VERSION);
    if field_ids.as_slice() != RESPONSE_FIELDS || !proto_ok {
        return Err(protocol_error("invalid storage.v2 response fields"));
    }

    let response_chunks = payload
        .get("response_chunks")
        .and_then(strict_u64)
        .unwrap_or(0);
    let response_final = payload
        .get("response_final")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = payload.get("status").and_then(strict_i64).unwrap_or(-1);
    let payload_empty = payload
        .get("payload_empty")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error_code_is_none = payload
        .get("error_code_is_none")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let error_message_is_none = payload
        .get("error_message_is_none")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let retryable = json_truthy(payload.get("retryable"));

    if response_chunks > 0
        && (!response_final
            || status != 0
            || !payload_empty
            || !error_code_is_none
            || !error_message_is_none
            || retryable)
    {
        return Err(protocol_error(
            "invalid storage.v2 streamed response terminator",
        ));
    }

    Ok(json!({
        "use_streamed_payload": response_chunks > 0,
        "status": status,
        "schema_id": schema_id,
        "retryable": retryable,
    }))
}

pub fn op_plan_request_segments(payload: &Value) -> RpcResult<Value> {
    let raw_lengths = payload
        .get("frame_lengths")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("frame_lengths must be a list of non-negative ints")
        })?;
    let mut lengths = Vec::with_capacity(raw_lengths.len());
    for item in raw_lengths {
        let len = strict_u64(item).ok_or_else(|| {
            RpcError::value_error("frame_lengths must be a list of non-negative ints")
        })? as usize;
        lengths.push(len);
    }
    let send_capacity = payload
        .get("send_capacity")
        .and_then(strict_u64)
        .ok_or_else(|| RpcError::value_error("send_capacity must be a non-negative int"))?
        as usize;

    let mut segments: Vec<[usize; 2]> = Vec::new();
    let mut start = 0usize;
    while start < lengths.len() {
        let mut end = start + 1;
        let mut size = lengths[start];
        while end < lengths.len() && size.saturating_add(lengths[end]) <= send_capacity {
            size += lengths[end];
            end += 1;
        }
        segments.push([start, end]);
        start = end;
    }

    let total_bytes: usize = lengths.iter().copied().sum();
    let fits_single_segment = !lengths.is_empty() && total_bytes <= send_capacity;

    Ok(json!({
        "segments": segments,
        "fits_single_segment": fits_single_segment,
        "total_bytes": total_bytes,
    }))
}

// ── Canonical MessagePack subset encoder/decoder ─────────────────────────

fn put_uint(out: &mut Vec<u8>, value: u64) {
    if value <= 0x7F {
        out.push(value as u8);
    } else if value <= 0xFF {
        out.push(0xCC);
        out.push(value as u8);
    } else if value <= 0xFFFF {
        out.push(0xCD);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= 0xFFFF_FFFF {
        out.push(0xCE);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(0xCF);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn put_binary(out: &mut Vec<u8>, value: &[u8]) -> RpcResult<()> {
    let length = value.len();
    if length <= 0xFF {
        out.push(0xC4);
        out.push(length as u8);
    } else if length <= 0xFFFF {
        out.push(0xC5);
        out.extend_from_slice(&(length as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(length) {
        out.push(0xC6);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(RpcError::value_error(
            "storage.v2 binary field exceeds u32 length",
        ));
    }
    out.extend_from_slice(value);
    Ok(())
}

fn put_string(out: &mut Vec<u8>, value: &str) -> RpcResult<()> {
    let bytes = value.as_bytes();
    let length = bytes.len();
    if length <= 31 {
        out.push(0xA0 | (length as u8));
    } else if length <= 0xFF {
        out.push(0xD9);
        out.push(length as u8);
    } else if length <= 0xFFFF {
        out.push(0xDA);
        out.extend_from_slice(&(length as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(length) {
        out.push(0xDB);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(RpcError::value_error(
            "storage.v2 string field exceeds u32 length",
        ));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_field_value(out: &mut Vec<u8>, value: &Value) -> RpcResult<()> {
    match value {
        Value::Null => {
            out.push(0xC0);
            Ok(())
        }
        Value::Bool(b) => {
            out.push(if *b { 0xC3 } else { 0xC2 });
            Ok(())
        }
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                put_uint(out, u);
                Ok(())
            } else if n.as_i64().is_some() {
                Err(RpcError::value_error(
                    "storage.v2 only encodes non-negative integers",
                ))
            } else {
                Err(RpcError::type_error(
                    "unsupported storage.v2 field value: float",
                ))
            }
        }
        Value::String(s) => put_string(out, s),
        Value::Array(arr) => {
            let length = arr.len();
            if length <= 15 {
                out.push(0x90 | (length as u8));
            } else if let Ok(len16) = u16::try_from(length) {
                out.push(0xDC);
                out.extend_from_slice(&len16.to_be_bytes());
            } else {
                return Err(RpcError::value_error("storage.v2 array exceeds u16 length"));
            }
            for item in arr {
                encode_field_value(out, item)?;
            }
            Ok(())
        }
        Value::Object(obj) => {
            if obj.len() == 1 {
                if let Some(b64) = obj.get("__bytes_b64__").and_then(Value::as_str) {
                    let bytes = B64.decode(b64).map_err(|err| {
                        RpcError::value_error(format!("invalid __bytes_b64__: {err}"))
                    })?;
                    return put_binary(out, &bytes);
                }
            }
            Err(RpcError::type_error(
                "unsupported storage.v2 field value: object",
            ))
        }
    }
}

pub fn op_encode_message(payload: &Value) -> RpcResult<Value> {
    let fields = payload
        .get("fields")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("fields must be an object mapping integer IDs"))?;
    if fields.len() > 15 {
        return Err(RpcError::value_error(
            "storage.v2 map supports at most 15 fields",
        ));
    }

    let mut pairs: Vec<(u64, &Value)> = Vec::with_capacity(fields.len());
    let mut prev: Option<u64> = None;
    for (k, v) in fields {
        let id = k
            .parse::<u64>()
            .map_err(|_| RpcError::value_error("storage.v2 field IDs must be non-negative ints"))?;
        if let Some(p) = prev {
            if id <= p {
                return Err(RpcError::value_error(
                    "storage.v2 fields must be added in increasing ID order",
                ));
            }
        }
        prev = Some(id);
        pairs.push((id, v));
    }

    let mut out = Vec::with_capacity(64);
    out.push(0x80 | (pairs.len() as u8));
    for (id, value) in pairs {
        put_uint(&mut out, id);
        encode_field_value(&mut out, value)?;
    }
    if out.len() > MAX_FRAME_BODY_BYTES {
        return Err(RpcError::value_error("storage.v2 frame body exceeds 8 MiB"));
    }

    Ok(json!({
        "body_b64": B64.encode(&out),
        "byte_len": out.len(),
    }))
}

struct MsgPackDecoder<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> MsgPackDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn take(&mut self, count: usize) -> RpcResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or_else(|| protocol_error("truncated storage.v2 frame body"))?;
        if end > self.data.len() {
            return Err(protocol_error("truncated storage.v2 frame body"));
        }
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn take_u16(&mut self) -> RpcResult<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn take_u32(&mut self) -> RpcResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn take_u64(&mut self) -> RpcResult<u64> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn decode_str(&mut self, len: usize) -> RpcResult<Value> {
        let slice = self.take(len)?;
        let s = std::str::from_utf8(slice)
            .map_err(|_| protocol_error("invalid UTF-8 in storage.v2 string"))?;
        Ok(Value::String(s.to_string()))
    }

    fn decode_bytes(&mut self, len: usize) -> RpcResult<Value> {
        let slice = self.take(len)?;
        Ok(json!({ "__bytes_b64__": B64.encode(slice) }))
    }

    fn decode_value(&mut self) -> RpcResult<Value> {
        let marker = self.take(1)?[0];
        match marker {
            0x00..=0x7F => Ok(Value::Number((marker as u64).into())),
            0x80..=0x8F => self.decode_map((marker & 0x0F) as usize),
            0x90..=0x9F => {
                let len = (marker & 0x0F) as usize;
                let mut arr = Vec::with_capacity(len);
                for _ in 0..len {
                    arr.push(self.decode_value()?);
                }
                Ok(Value::Array(arr))
            }
            0xA0..=0xBF => self.decode_str((marker & 0x1F) as usize),
            0xC0 => Ok(Value::Null),
            0xC2 => Ok(Value::Bool(false)),
            0xC3 => Ok(Value::Bool(true)),
            0xC4 => {
                let len = self.take(1)?[0] as usize;
                self.decode_bytes(len)
            }
            0xC5 => {
                let len = self.take_u16()? as usize;
                self.decode_bytes(len)
            }
            0xC6 => {
                let len = self.take_u32()? as usize;
                self.decode_bytes(len)
            }
            0xCC => Ok(Value::Number((self.take(1)?[0] as u64).into())),
            0xCD => Ok(Value::Number((self.take_u16()? as u64).into())),
            0xCE => Ok(Value::Number((self.take_u32()? as u64).into())),
            0xCF => Ok(Value::Number(self.take_u64()?.into())),
            0xD9 => {
                let len = self.take(1)?[0] as usize;
                self.decode_str(len)
            }
            0xDA => {
                let len = self.take_u16()? as usize;
                self.decode_str(len)
            }
            0xDB => {
                let len = self.take_u32()? as usize;
                self.decode_str(len)
            }
            0xDC => {
                let len = self.take_u16()? as usize;
                let mut arr = Vec::with_capacity(len);
                for _ in 0..len {
                    arr.push(self.decode_value()?);
                }
                Ok(Value::Array(arr))
            }
            _ => Err(protocol_error(format!(
                "unsupported storage.v2 marker 0x{marker:02x}"
            ))),
        }
    }

    fn decode_map(&mut self, len: usize) -> RpcResult<Value> {
        let mut map = Map::with_capacity(len);
        for _ in 0..len {
            let key_val = self.decode_value()?;
            let key_str = match key_val {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s,
                _ => {
                    return Err(protocol_error(
                        "storage.v2 map key must be integer or string",
                    ))
                }
            };
            let val = self.decode_value()?;
            map.insert(key_str, val);
        }
        Ok(Value::Object(map))
    }

    fn finished(&self) -> bool {
        self.offset == self.data.len()
    }
}

pub fn op_decode_message(payload: &Value) -> RpcResult<Value> {
    let body = decode_b64_field(payload, "body_b64")?;
    let mut decoder = MsgPackDecoder::new(&body);
    let value = decoder.decode_value()?;
    if !value.is_object() || !decoder.finished() {
        return Err(protocol_error("storage.v2 frame body is not one flat map"));
    }
    Ok(json!({ "fields": value }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_vector_and_append() {
        let res = op_crc32c(&json!({ "data_b64": B64.encode(b"123456789") })).unwrap();
        assert_eq!(res["crc"], 0xE306_9283u64);
        let p1 = op_crc32c(&json!({ "data_b64": B64.encode(b"1234") })).unwrap()["crc"]
            .as_u64()
            .unwrap();
        let p2 = op_crc32c(&json!({ "data_b64": B64.encode(b"56789"), "crc": p1 })).unwrap();
        assert_eq!(p2["crc"], 0xE306_9283u64);
    }

    #[test]
    fn derive_auth_token_bounds_and_determinism() {
        assert!(op_derive_auth_token(&json!({ "secret_b64": B64.encode(b"short") })).is_err());
        let ok =
            op_derive_auth_token(&json!({ "secret_b64": B64.encode(vec![b'x'; 32]) })).unwrap();
        assert_eq!(ok["token_hex"].as_str().unwrap().len(), 64);
        let too_long = op_derive_auth_token(&json!({ "secret_b64": B64.encode(vec![b'x'; 257]) }));
        assert!(too_long.is_err());
    }

    #[test]
    fn admit_request_text_bounds_and_nul() {
        assert!(
            op_admit_request_text(&json!({ "operation": "record.get", "command_id": null }))
                .is_ok()
        );
        assert!(op_admit_request_text(&json!({ "operation": "", "command_id": null })).is_err());
        assert!(op_admit_request_text(
            &json!({ "operation": "a".repeat(129), "command_id": null })
        )
        .is_err());
        assert!(
            op_admit_request_text(&json!({ "operation": "a\0b", "command_id": null })).is_err()
        );
        assert!(
            op_admit_request_text(&json!({ "operation": "record.put", "command_id": "" })).is_err()
        );
        assert!(op_admit_request_text(
            &json!({ "operation": "record.put", "command_id": "c".repeat(257) })
        )
        .is_err());
    }

    #[test]
    fn validate_hello_args_and_ack() {
        let valid = op_validate_hello_args(&json!({
            "owner_id": 7,
            "tenant_id": 3,
            "schema_ids": [71, 70, 71],
            "secret_b64": B64.encode(vec![b's'; 32]),
        }))
        .unwrap();
        assert_eq!(valid["schemas"], json!([70, 71]));
        assert!(valid["token_b64"].is_string());

        assert!(op_validate_hello_args(&json!({
            "owner_id": true,
            "tenant_id": 1,
            "schema_ids": [71],
        }))
        .is_err());
        assert!(op_validate_hello_args(&json!({
            "owner_id": 1,
            "tenant_id": null,
            "schema_ids": [0],
        }))
        .is_err());

        let corr = B64.encode(b"tofu-diff-0001\x01\x01");
        let ack = op_validate_hello_ack(&json!({
            "kind": KIND_RESPONSE,
            "correlation_b64": corr,
            "expected_correlation_b64": corr,
            "status": 0,
            "schema_id": 71,
            "offered_schemas": [70, 71],
        }))
        .unwrap();
        assert_eq!(ack["schema_id"], 71);

        let err = op_validate_hello_ack(&json!({
            "kind": KIND_RESPONSE,
            "correlation_b64": corr,
            "expected_correlation_b64": corr,
            "status": 403,
            "error_code": "unauthorized",
            "error_message": "denied",
            "retryable": false,
            "schema_id": 71,
            "offered_schemas": [71],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "StorageV2Error");
    }

    #[test]
    fn validate_commit_envelope_checks_bounds() {
        let plain = op_validate_commit_envelope(&json!({ "envelope": {"version": 1} })).unwrap();
        assert_eq!(plain["wrapped"], false);
        assert_eq!(plain["value"], json!({"version": 1}));

        let wrapped = op_validate_commit_envelope(&json!({
            "envelope": {
                "_storageCommitContract": COMMITTED_EVENTS_CONTRACT,
                "value": {"ok": true},
                "events": [{"contract": "storage.commit-notice/v1"}],
            }
        }))
        .unwrap();
        assert_eq!(wrapped["wrapped"], true);
        assert_eq!(wrapped["value"], json!({"ok": true}));

        let bad = op_validate_commit_envelope(&json!({
            "envelope": {
                "_storageCommitContract": "wrong",
                "value": 1,
                "events": [],
            }
        }))
        .unwrap_err();
        assert_eq!(bad.error_type, "StorageV2ProtocolError");
    }

    #[test]
    fn plan_request_segments_and_msgpack_roundtrip() {
        let plan = op_plan_request_segments(&json!({
            "frame_lengths": [40, 50, 30, 80],
            "send_capacity": 100,
        }))
        .unwrap();
        assert_eq!(plan["segments"], json!([[0, 2], [2, 3], [3, 4]]));
        assert_eq!(plan["fits_single_segment"], false);

        let encoded = op_encode_message(&json!({
            "fields": {
                "0": 1,
                "2": { "__bytes_b64__": B64.encode(b"corr-12345678901") },
                "8": "record.get",
                "16": true,
                "19": [70, 71],
            }
        }))
        .unwrap();
        let decoded = op_decode_message(&json!({
            "body_b64": encoded["body_b64"],
        }))
        .unwrap();
        assert_eq!(decoded["fields"]["0"], 1);
        assert_eq!(decoded["fields"]["8"], "record.get");
        assert_eq!(decoded["fields"]["16"], true);
        assert_eq!(decoded["fields"]["19"], json!([70, 71]));
    }
}
