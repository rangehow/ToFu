//! Manager-published connection file used by the resident storage clients.

use std::path::Path;

use serde_json::Value;

use crate::{ClientConfig, StorageBackend};

fn decode_hex_token(hex: &str) -> Result<Vec<u8>, String> {
    if hex.is_empty() || hex.len() & 1 != 0 {
        return Err("token_hex must be non-empty even-length hex".into());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).map_err(|_| "invalid UTF-8 in token_hex")?;
        let byte = u8::from_str_radix(s, 16).map_err(|_| "invalid hex digit in token_hex")?;
        out.push(byte);
    }
    Ok(out)
}

/// Read the authenticated owner and loopback connection parameters published by the manager.
pub fn read_connection_file(path: &Path) -> Result<ClientConfig, String> {
    read_connection_file_for_owner(path, None)
}

/// Open a manager document with an optional configured owner for legacy TofuDB documents.
pub fn read_connection_file_for_owner(
    path: &Path,
    expected_owner: Option<u64>,
) -> Result<ClientConfig, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed reading storage config {}: {err}", path.display()))?;
    let cfg: Value =
        serde_json::from_str(&raw).map_err(|err| format!("invalid storage config JSON: {err}"))?;
    let host = cfg
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    if host != "127.0.0.1" && host != "::1" && host != "localhost" {
        return Err(format!(
            "storage config host must be loopback, got {host:?}"
        ));
    }
    let port = cfg
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "storage config requires positive port".to_owned())?;
    let declared_owner = cfg
        .get("owner_user_id")
        .or_else(|| cfg.get("ownerId"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0);
    if expected_owner
        .zip(declared_owner)
        .is_some_and(|(expected, declared)| expected != declared)
    {
        return Err("storage config owner does not match the configured owner".into());
    }
    let backend = match (
        cfg.get("backend").and_then(Value::as_str),
        cfg.get("protocol"),
    ) {
        (None | Some("tofudb"), None) => StorageBackend::TofuDb,
        (None | Some("tofudb"), Some(protocol)) if protocol == 2 || protocol == "storage.v2" => {
            StorageBackend::TofuDb
        }
        (Some("sqlite"), Some(protocol)) if protocol == crate::sql_session::protocol() => {
            StorageBackend::Sqlite
        }
        (Some("postgres"), Some(protocol)) if protocol == crate::sql_session::protocol() => {
            StorageBackend::Postgres
        }
        _ => return Err("storage config backend and wire protocol do not match".into()),
    };
    let owner_user_id = declared_owner
        .or(expected_owner.filter(|_| backend == StorageBackend::TofuDb))
        .filter(|&id| id > 0)
        .ok_or_else(|| "storage config requires positive owner_user_id/ownerId".to_owned())?;
    let tenant_id = match cfg.get("tenant_id").or_else(|| cfg.get("tenantId")) {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            raw.as_u64()
                .filter(|id| *id > 0)
                .ok_or_else(|| "storage config requires a positive tenant ID".to_owned())?,
        ),
    };
    let token = if let Some(hex) = cfg.get("token_hex").and_then(Value::as_str) {
        decode_hex_token(hex)?
    } else if let Some(raw_token) = cfg
        .get("token")
        .or_else(|| cfg.get("authToken"))
        .and_then(Value::as_str)
    {
        raw_token.as_bytes().to_vec()
    } else {
        return Err("storage config requires token, authToken, or token_hex".into());
    };
    let mut config = ClientConfig::new(host, port, &token, owner_user_id, tenant_id);
    config.backend = backend;
    config.unix_socket = cfg
        .get("unixSocket")
        .or_else(|| cfg.get("unix_socket"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    Ok(config)
}
