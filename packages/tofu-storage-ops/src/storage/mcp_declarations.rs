//! Durable MCP wire declarations codec (zlib + RFC 1924 base85 + slot validation).

use serde_json::{json, Map, Value};

use crate::codecs::{zlib_compress_level, zlib_decompress_bounded};
use crate::rpc::{RpcError, RpcResult};

const SLOT_VERSION: i64 = 2;
const LEGACY_SLOT_VERSION: i64 = 1;
const WIRE_FIELD: &str = "wireZlibBase85";
const LEGACY_WIRE_FIELD: &str = "wireJson";

const B85_ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn mcp_err(msg: impl Into<String>) -> RpcError {
    RpcError::new("MCPDeclarationError", msg)
}

/// Exact Python `base64.b85encode` (RFC 1924 alphabet).
pub fn b85_encode(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    let mut out = Vec::with_capacity((data.len() * 5).div_ceil(4));
    let mut idx = 0usize;
    while idx < data.len() {
        let rem = data.len() - idx;
        let chunk_len = rem.min(4);
        let mut buf = [0u8; 4];
        buf[..chunk_len].copy_from_slice(&data[idx..idx + chunk_len]);
        let mut word = u32::from_be_bytes(buf);
        let mut digits = [0u8; 5];
        for i in (0..5).rev() {
            digits[i] = B85_ALPHABET[(word % 85) as usize];
            word /= 85;
        }
        let emit = if chunk_len == 4 { 5 } else { chunk_len + 1 };
        out.extend_from_slice(&digits[..emit]);
        idx += chunk_len;
    }
    String::from_utf8(out).expect("ASCII b85 alphabet")
}

/// Exact Python `base64.b85decode` (RFC 1924 alphabet).
pub fn b85_decode(text: &str) -> Result<Vec<u8>, &'static str> {
    if !text.is_ascii() {
        return Err("non-ascii");
    }
    let mut table = [255u8; 128];
    for (i, &b) in B85_ALPHABET.iter().enumerate() {
        table[b as usize] = i as u8;
    }
    let bytes = text.as_bytes();
    let rem = bytes.len() % 5;
    if rem == 1 {
        return Err("invalid length");
    }
    let full = bytes.len() - rem;
    let mut out = Vec::with_capacity((bytes.len() * 4) / 5);
    for chunk in bytes[..full].chunks_exact(5) {
        let mut acc: u64 = 0;
        for &b in chunk {
            let v = *table.get(b as usize).unwrap_or(&255);
            if v == 255 {
                return Err("invalid char");
            }
            acc = acc * 85 + u64::from(v);
        }
        if acc > u64::from(u32::MAX) {
            return Err("overflow");
        }
        out.extend_from_slice(&(acc as u32).to_be_bytes());
    }
    if rem > 0 {
        let mut acc: u64 = 0;
        for &b in &bytes[full..] {
            let v = *table.get(b as usize).unwrap_or(&255);
            if v == 255 {
                return Err("invalid char");
            }
            acc = acc * 85 + u64::from(v);
        }
        for _ in rem..5 {
            acc = acc * 85 + 84;
        }
        if acc > u64::from(u32::MAX) {
            return Err("overflow");
        }
        let be = (acc as u32).to_be_bytes();
        out.extend_from_slice(&be[..(rem - 1)]);
    }
    Ok(out)
}

fn pack_wire_str(wire_text: &str) -> RpcResult<String> {
    let comp = zlib_compress_level(wire_text.as_bytes(), 9)
        .map_err(|_| mcp_err("Malformed MCP declaration wire"))?;
    Ok(b85_encode(&comp))
}

fn unpack_wire_val(packed: &Value, max_bytes: usize) -> RpcResult<String> {
    let Some(s) = packed.as_str() else {
        return Err(mcp_err("Malformed MCP declaration wire"));
    };
    let decoded = b85_decode(s).map_err(|_| mcp_err("Malformed MCP declaration wire"))?;
    let raw = zlib_decompress_bounded(&decoded, max_bytes).map_err(|e| match e {
        crate::codecs::ZlibDecodeError::LengthMismatch => {
            mcp_err("Malformed or oversized MCP declaration wire")
        }
        crate::codecs::ZlibDecodeError::Corrupt => mcp_err("Malformed MCP declaration wire"),
    })?;
    String::from_utf8(raw).map_err(|_| mcp_err("Malformed MCP declaration wire"))
}

fn legacy_wire_text(slot: &Map<String, Value>, max_bytes: usize) -> RpcResult<String> {
    let Some(wire) = slot.get(LEGACY_WIRE_FIELD).and_then(Value::as_str) else {
        return Err(mcp_err("Malformed or oversized MCP declaration wire"));
    };
    if wire.len() > max_bytes {
        return Err(mcp_err("Malformed or oversized MCP declaration wire"));
    }
    Ok(wire.to_owned())
}

fn validate_slot_obj(slot_val: &Value) -> RpcResult<&Map<String, Value>> {
    let Some(slot) = slot_val.as_object() else {
        return Err(mcp_err("Unsupported MCP declaration slot"));
    };
    let version = slot.get("version").and_then(Value::as_i64);
    if !matches!(version, Some(LEGACY_SLOT_VERSION) | Some(SLOT_VERSION)) {
        return Err(mcp_err("Unsupported MCP declaration slot"));
    }
    let owner = slot.get("ownerUserId").and_then(Value::as_i64);
    let conv = slot.get("conversationId").and_then(Value::as_str);
    if !owner.is_some_and(|v| v >= 1) || !conv.is_some_and(|c| !c.trim().is_empty()) {
        return Err(mcp_err("Malformed MCP declaration identity"));
    }
    Ok(slot)
}

pub fn op_pack_wire(payload: &Value) -> RpcResult<Value> {
    let wire_text = payload
        .get("wire_text")
        .and_then(Value::as_str)
        .ok_or_else(|| mcp_err("Malformed MCP declaration wire"))?;
    Ok(Value::String(pack_wire_str(wire_text)?))
}

pub fn op_unpack_wire(payload: &Value) -> RpcResult<Value> {
    let packed = payload.get("packed").unwrap_or(&Value::Null);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(512 * 1024) as usize;
    Ok(Value::String(unpack_wire_val(packed, max_bytes)?))
}

pub fn op_validate_slot(payload: &Value) -> RpcResult<Value> {
    let slot = validate_slot_obj(payload.get("slot").unwrap_or(&Value::Null))?;
    Ok(Value::Object(slot.clone()))
}

pub fn op_extract_wire_text(payload: &Value) -> RpcResult<Value> {
    let slot_val = payload.get("slot").unwrap_or(&Value::Null);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(512 * 1024) as usize;
    let slot = validate_slot_obj(slot_val)?;
    if let Some(ident) = payload.get("identity").and_then(Value::as_object) {
        for (k, v) in ident {
            if slot.get(k) != Some(v) {
                return Ok(Value::Null);
            }
        }
    }
    if slot.get("reset") == Some(&Value::Bool(true)) {
        return Ok(Value::Null);
    }
    let wire = if slot.get("version").and_then(Value::as_i64) == Some(SLOT_VERSION) {
        unpack_wire_val(slot.get(WIRE_FIELD).unwrap_or(&Value::Null), max_bytes)?
    } else {
        legacy_wire_text(slot, max_bytes)?
    };
    Ok(Value::String(wire))
}

pub fn op_compact_slot(payload: &Value) -> RpcResult<Value> {
    let slot_val = payload.get("slot").unwrap_or(&Value::Null);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(512 * 1024) as usize;
    let slot = validate_slot_obj(slot_val)?;
    if slot.get("version").and_then(Value::as_i64) != Some(LEGACY_SLOT_VERSION)
        || slot.get("reset") == Some(&Value::Bool(true))
    {
        return Ok(json!({"changed": false}));
    }
    let packed = pack_wire_str(&legacy_wire_text(slot, max_bytes)?)?;
    let mut next = Map::new();
    for (k, v) in slot {
        if k != LEGACY_WIRE_FIELD {
            next.insert(k.clone(), v.clone());
        }
    }
    next.insert("version".into(), json!(SLOT_VERSION));
    next.insert(WIRE_FIELD.into(), Value::String(packed));
    Ok(json!({"changed": true, "slot": Value::Object(next)}))
}
