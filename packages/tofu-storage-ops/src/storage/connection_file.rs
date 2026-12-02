//! Authenticated connection-file validation and atomic 0600 publication.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::codecs::canonical_json_utf8;
use crate::rpc::{RpcError, RpcResult};

fn rt_err(msg: impl Into<String>) -> RpcError {
    RpcError::runtime(msg)
}

fn resolve_connection_path(raw: &str) -> RpcResult<PathBuf> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(rt_err("TOFU_STORAGE_CONNECTION_FILE must be absolute"));
    }
    let Some(parent_raw) = path.parent() else {
        return Err(rt_err("storage connection-file directory does not exist"));
    };
    let parent = fs::canonicalize(parent_raw)
        .map_err(|_| rt_err("storage connection-file directory does not exist"))?;
    if !parent.is_dir() {
        return Err(rt_err("storage connection-file directory does not exist"));
    }
    let Some(name) = path.file_name() else {
        return Err(rt_err("TOFU_STORAGE_CONNECTION_FILE must be absolute"));
    };
    Ok(parent.join(name))
}

fn validate_doc_inner(
    doc: &Value,
    v1_format: &str,
    v1_protocol: &Value,
    native_schema: &Value,
) -> RpcResult<Value> {
    let Some(obj) = doc.as_object() else {
        return Err(rt_err("storage connection file must contain an object"));
    };
    let native_format = native_schema["properties"]["format"]["const"]
        .as_str()
        .unwrap_or("");
    let native = obj.get("format").and_then(Value::as_str) == Some(native_format);
    let expected_keys: HashSet<&str> = if native {
        native_schema["required"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    } else {
        ["format", "protocol", "host", "port", "token", "backend"]
            .into_iter()
            .collect()
    };
    let actual_keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    if actual_keys != expected_keys {
        return Err(rt_err("storage connection file has an invalid schema"));
    }
    if !native && obj.get("format").and_then(Value::as_str) != Some(v1_format) {
        return Err(rt_err("storage connection file format mismatch"));
    }
    let expected_proto = if native {
        &native_schema["properties"]["protocol"]["const"]
    } else {
        v1_protocol
    };
    let proto_val = obj.get("protocol").unwrap_or(&Value::Null);
    if proto_val != expected_proto || (native && proto_val.as_i64().is_none()) {
        return Err(rt_err("storage connection file protocol mismatch"));
    }
    let host = obj.get("host").and_then(Value::as_str).unwrap_or("");
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(rt_err("storage connection endpoint must be loopback-only"));
    }
    let port = obj.get("port").and_then(Value::as_i64);
    if !port.is_some_and(|p| (1..=65535).contains(&p)) {
        return Err(rt_err("storage connection file has an invalid port"));
    }
    let Some(token) = obj.get("token").and_then(Value::as_str) else {
        return Err(rt_err("storage connection file has an invalid token"));
    };
    if !(32..=512).contains(&token.len()) {
        return Err(rt_err("storage connection file has an invalid token"));
    }
    let backend = obj.get("backend").and_then(Value::as_str).unwrap_or("");
    if !matches!(backend, "sqlite" | "postgres" | "tofudb") {
        return Err(rt_err("storage connection file has an invalid backend"));
    }
    if native {
        if backend != "tofudb" || token.len() > 256 || !token.is_ascii() {
            return Err(rt_err("native storage connection identity is invalid"));
        }
        for name in ["ownerId", "pid", "processStartTime"] {
            if !obj.get(name).and_then(Value::as_i64).is_some_and(|v| v > 0) {
                return Err(rt_err("native storage connection identity is invalid"));
            }
        }
        let tenant = obj.get("tenantId").unwrap_or(&Value::Null);
        if !tenant.is_null() && !tenant.as_i64().is_some_and(|v| v > 0) {
            return Err(rt_err("native storage tenant is invalid"));
        }
        for name in ["projectPath", "dataDirectory"] {
            let Some(p) = obj.get(name).and_then(Value::as_str) else {
                return Err(rt_err("native storage project/data directory is invalid"));
            };
            if !Path::new(p).is_absolute() {
                return Err(rt_err("native storage project/data directory is invalid"));
            }
        }
        for name in ["binarySha256", "serviceId"] {
            let Some(val) = obj.get(name).and_then(Value::as_str) else {
                return Err(rt_err("native storage generation is invalid"));
            };
            let pat = native_schema["properties"][name]["pattern"]
                .as_str()
                .unwrap_or("");
            let anchored = format!("^(?:{pat})$");
            let re = Regex::new(&anchored)
                .map_err(|_| rt_err("native storage generation is invalid"))?;
            if !re.is_match(val) {
                return Err(rt_err("native storage generation is invalid"));
            }
        }
        let Some(proj) = obj.get("searchProjectionDirectory").and_then(Value::as_str) else {
            return Err(rt_err("native search projection directory is invalid"));
        };
        if !Path::new(proj).is_absolute() {
            return Err(rt_err("native search projection directory is invalid"));
        }
        let fp = obj.get("nativeFastpath").unwrap_or(&Value::Null);
        if !fp.is_null() {
            let Some(fp_obj) = fp.as_object() else {
                return Err(rt_err("native fastpath descriptor is invalid"));
            };
            let req: HashSet<&str> = native_schema["properties"]["nativeFastpath"]["required"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let got: HashSet<&str> = fp_obj.keys().map(String::as_str).collect();
            if got != req {
                return Err(rt_err("native fastpath descriptor is invalid"));
            }
            for name in ["durableAuthority", "localAuthority", "shadowDirectory"] {
                let Some(p) = fp_obj.get(name).and_then(Value::as_str) else {
                    return Err(rt_err("native fastpath directory is invalid"));
                };
                if !Path::new(p).is_absolute() {
                    return Err(rt_err("native fastpath directory is invalid"));
                }
            }
            let interval = fp_obj.get("syncIntervalMs").unwrap_or(&Value::Null);
            if !interval.is_null() && !interval.as_i64().is_some_and(|v| v > 0) {
                return Err(rt_err("native fastpath interval is invalid"));
            }
        }
    }
    Ok(doc.clone())
}

pub fn op_validate(payload: &Value) -> RpcResult<Value> {
    let doc = payload.get("document").unwrap_or(&Value::Null);
    let v1_format = payload
        .get("v1_format")
        .and_then(Value::as_str)
        .unwrap_or("tofu.storage-connection/v1");
    let v1_proto = payload.get("v1_protocol").unwrap_or(&Value::Null);
    let schema = payload.get("native_schema").unwrap_or(&Value::Null);
    validate_doc_inner(doc, v1_format, v1_proto, schema)
}

pub fn op_read(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let v1_format = payload
        .get("v1_format")
        .and_then(Value::as_str)
        .unwrap_or("tofu.storage-connection/v1");
    let v1_proto = payload.get("v1_protocol").unwrap_or(&Value::Null);
    let schema = payload.get("native_schema").unwrap_or(&Value::Null);
    let max_bytes = schema["x-maxBytes"].as_u64().unwrap_or(16384);
    let resolved = resolve_connection_path(raw_path)?;
    let meta = fs::symlink_metadata(&resolved)
        .map_err(|_| rt_err("storage connection file is not available"))?;
    let ftype = meta.file_type();
    if ftype.is_symlink() || !ftype.is_file() {
        return Err(rt_err("storage connection file must be a regular file"));
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        return Err(rt_err("storage connection file permissions are too broad"));
    }
    let size = meta.size();
    if size == 0 || size > max_bytes {
        return Err(rt_err("storage connection file has an invalid size"));
    }
    let text = fs::read_to_string(&resolved)
        .map_err(|_| rt_err("storage connection file is unreadable"))?;
    let doc: Value =
        serde_json::from_str(&text).map_err(|_| rt_err("storage connection file is unreadable"))?;
    validate_doc_inner(&doc, v1_format, v1_proto, schema)
}

pub fn op_write(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let doc_in = payload.get("document").unwrap_or(&Value::Null);
    let v1_format = payload
        .get("v1_format")
        .and_then(Value::as_str)
        .unwrap_or("tofu.storage-connection/v1");
    let v1_proto = payload.get("v1_protocol").unwrap_or(&Value::Null);
    let schema = payload.get("native_schema").unwrap_or(&Value::Null);
    let max_bytes = schema["x-maxBytes"].as_u64().unwrap_or(16384) as usize;
    let resolved = resolve_connection_path(raw_path)?;
    let validated = validate_doc_inner(doc_in, v1_format, v1_proto, schema)?;
    let encoded = canonical_json_utf8(&validated)?;
    if encoded.len() > max_bytes {
        return Err(rt_err("storage connection file has an invalid size"));
    }
    let fname = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("conn");
    let temp = resolved.with_file_name(format!(".{fname}.tmp-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(encoded.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&temp, &resolved)?;
        if let Some(parent) = resolved.parent() {
            let dir = File::open(parent)?;
            dir.sync_all()?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(rt_err(format!(
            "failed to write storage connection file: {err}"
        )));
    }
    Ok(json!({"ok": true}))
}

pub fn op_remove(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let token = payload.get("token").and_then(Value::as_str).unwrap_or("");
    let resolved = resolve_connection_path(raw_path)?;
    let Ok(doc) = op_read(payload) else {
        return Ok(json!(false));
    };
    if doc.get("token").and_then(Value::as_str) != Some(token) {
        return Ok(json!(false));
    }
    let _ = fs::remove_file(&resolved);
    Ok(json!(true))
}
