#![forbid(unsafe_code)]
//! Pure-Rust CRC32C native-accelerator cache key, eviction planning, and staging classification.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const DEFAULT_MAX_SOURCE_BYTES: usize = 16 * 1024;
pub const DEFAULT_MAX_CACHE_KEYS: usize = 8;

fn is_hex_24(name: &str) -> bool {
    name.len() == 24
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn op_crc_cache_key(payload: &Value) -> RpcResult<Value> {
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("source must be a string"))?;
    let soabi = payload
        .get("soabi")
        .and_then(Value::as_str)
        .unwrap_or("None");
    let machine = payload.get("machine").and_then(Value::as_str).unwrap_or("");
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_SOURCE_BYTES);

    if source.len() > max_source_bytes {
        return Ok(json!({ "ok": false, "reason": "source_too_large" }));
    }

    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.update([0u8]);
    hasher.update(soabi.as_bytes());
    hasher.update([0u8]);
    hasher.update(machine.as_bytes());
    let digest = hex::encode(hasher.finalize());
    Ok(json!({
        "ok": true,
        "key": &digest[..24],
    }))
}

pub fn op_crc_select_eviction_order(payload: &Value) -> RpcResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("entries must be an array"))?;
    let max_cache_keys = payload
        .get("max_cache_keys")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_CACHE_KEYS);

    let mut keys: Vec<(&str, i64)> = Vec::new();
    for entry in entries {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            return Ok(json!({ "valid": false, "needs_eviction": false, "candidates": [] }));
        };
        if name == "compile.lock" {
            continue;
        }
        let owned_dir = entry
            .get("owned_dir")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_hex_24(name) || !owned_dir {
            return Ok(json!({ "valid": false, "needs_eviction": false, "candidates": [] }));
        }
        let mtime_ns = entry.get("mtime_ns").and_then(Value::as_i64).unwrap_or(0);
        keys.push((name, mtime_ns));
    }

    let needs_eviction = keys.len() >= max_cache_keys;
    if needs_eviction {
        keys.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
    }
    let candidates: Vec<&str> = if needs_eviction {
        keys.into_iter().map(|(name, _)| name).collect()
    } else {
        Vec::new()
    };

    Ok(json!({
        "valid": true,
        "needs_eviction": needs_eviction,
        "candidates": candidates,
    }))
}

pub fn op_crc_classify_staging_entries(payload: &Value) -> RpcResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("entries must be an array"))?;

    let mut remove_dirs: Vec<&str> = Vec::new();
    for entry in entries {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            return Ok(json!({ "ok": false, "remove_dirs": [] }));
        };
        if name == "compile.lock" || name == "_tofudb_crc32c_native.so" {
            let owned_file = entry
                .get("owned_file")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !owned_file {
                return Ok(json!({ "ok": false, "remove_dirs": [] }));
            }
        } else if name.starts_with("build-")
            && entry
                .get("owned_dir")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            let Some(children) = entry.get("children").and_then(Value::as_array) else {
                return Ok(json!({ "ok": false, "remove_dirs": [] }));
            };
            for child in children {
                let cname = child.get("name").and_then(Value::as_str).unwrap_or("");
                let owned_private = child
                    .get("owned_file_private")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if (cname != "_tofudb_crc32c_native.c" && cname != "_tofudb_crc32c_native.so")
                    || !owned_private
                {
                    return Ok(json!({ "ok": false, "remove_dirs": [] }));
                }
            }
            remove_dirs.push(name);
        } else {
            return Ok(json!({ "ok": false, "remove_dirs": [] }));
        }
    }

    Ok(json!({
        "ok": true,
        "remove_dirs": remove_dirs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_enforces_budget_and_hex_length() {
        let ok = op_crc_cache_key(&json!({
            "source": "int main() {}",
            "soabi": "cpython-312-x86_64-linux-gnu",
            "machine": "x86_64",
        }))
        .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["key"].as_str().unwrap().len(), 24);

        let too_big = op_crc_cache_key(&json!({
            "source": "x".repeat(DEFAULT_MAX_SOURCE_BYTES + 1),
            "soabi": "abi",
            "machine": "x86_64",
        }))
        .unwrap();
        assert_eq!(too_big["ok"], false);
    }

    #[test]
    fn eviction_order_sorts_oldest_first_and_rejects_foreign() {
        let mut entries = vec![json!({"name": "compile.lock", "mtime_ns": 0, "owned_dir": false})];
        for i in 0..8 {
            entries.push(json!({
                "name": format!("{i:024x}"),
                "mtime_ns": 100 - i,
                "owned_dir": true,
            }));
        }
        let res = op_crc_select_eviction_order(&json!({ "entries": entries })).unwrap();
        assert_eq!(res["valid"], true);
        assert_eq!(res["needs_eviction"], true);
        assert_eq!(res["candidates"][0], format!("{:024x}", 7));

        let bad = op_crc_select_eviction_order(&json!({
            "entries": [{"name": "not-a-hex-key", "mtime_ns": 1, "owned_dir": true}]
        }))
        .unwrap();
        assert_eq!(bad["valid"], false);
    }

    #[test]
    fn staging_classifier_identifies_stale_build_dirs() {
        let res = op_crc_classify_staging_entries(&json!({
            "entries": [
                {"name": "compile.lock", "owned_file": true, "owned_dir": false},
                {
                    "name": "build-abc",
                    "owned_file": false,
                    "owned_dir": true,
                    "children": [
                        {"name": "_tofudb_crc32c_native.c", "owned_file_private": true}
                    ]
                }
            ]
        }))
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["remove_dirs"], json!(["build-abc"]));

        let bad = op_crc_classify_staging_entries(&json!({
            "entries": [{"name": "unexpected.txt", "owned_file": true, "owned_dir": false}]
        }))
        .unwrap();
        assert_eq!(bad["ok"], false);
    }
}
