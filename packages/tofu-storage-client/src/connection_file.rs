//! Manager-published connection file used by the resident storage clients.

use std::fs::OpenOptions;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{ClientConfig, StorageBackend};

/// Manager-provided binding to the admitted external connection scope.
pub const ADMITTED_STORAGE_SCOPE_ENV: &str = "_TOFU_ADMITTED_STORAGE_SCOPE_SHA256";

fn read_document(path: &Path) -> io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "storage config is not a regular file",
        ));
    }
    let mut document = String::new();
    file.take(metadata.len().saturating_add(1))
        .read_to_string(&mut document)?;
    if document.len() as u64 != metadata.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage config changed while reading",
        ));
    }
    Ok(document)
}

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

fn parse_scope_id(
    document: &Map<String, Value>,
    aliases: [&str; 2],
    allow_null: bool,
    invalid: &str,
    conflict: &str,
) -> Result<Option<u64>, String> {
    let mut declared = None;
    for raw in aliases.into_iter().filter_map(|key| document.get(key)) {
        let id = if allow_null && raw.is_null() {
            None
        } else {
            Some(
                raw.as_u64()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| invalid.to_owned())?,
            )
        };
        if declared.is_some_and(|previous| previous != id) {
            return Err(conflict.into());
        }
        declared = Some(id);
    }
    Ok(declared.flatten())
}

/// Resolve a configured storage scope ID. Missing or blank settings use the
/// personal scope (1), while an explicitly invalid ID is rejected.
pub fn parse_configured_scope_id(raw: Option<&str>) -> Option<u64> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("1")
        .parse()
        .ok()
        .filter(|id| *id > 0)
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
    let raw = read_document(path)
        .map_err(|err| format!("failed reading storage config {}: {err}", path.display()))?;
    let cfg: Value =
        serde_json::from_str(&raw).map_err(|err| format!("invalid storage config JSON: {err}"))?;
    let cfg = cfg
        .as_object()
        .ok_or("storage config must be a JSON object")?;
    let host = cfg
        .get("host")
        .map(|value| value.as_str().ok_or("storage config host must be a string"))
        .transpose()?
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
    let declared_owner = parse_scope_id(
        cfg,
        ["owner_user_id", "ownerId"],
        false,
        "storage config requires positive owner_user_id/ownerId",
        "storage config owner fields disagree",
    )?;
    if expected_owner
        .zip(declared_owner)
        .is_some_and(|(expected, declared)| expected != declared)
    {
        return Err("storage config owner does not match the configured owner".into());
    }
    let backend_name = cfg
        .get("backend")
        .map(|value| {
            value
                .as_str()
                .ok_or("storage config backend must be a string")
        })
        .transpose()?;
    let backend = match (backend_name, cfg.get("protocol")) {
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
        .or(expected_owner.filter(|_| backend.capabilities().allows_legacy_owner_fallback))
        .filter(|&id| id > 0)
        .ok_or_else(|| "storage config requires positive owner_user_id/ownerId".to_owned())?;
    let tenant_id = parse_scope_id(
        cfg,
        ["tenant_id", "tenantId"],
        true,
        "storage config requires a positive tenant ID",
        "storage config tenant fields disagree",
    )?;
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

fn connection_scope_sha256(config: &ClientConfig) -> String {
    let scope = json!([config.backend.name(), config.owner_id, config.tenant_id]);
    format!("{:x}", Sha256::digest(scope.to_string().as_bytes()))
}

/// Read a connection and verify the scope pinned by the supervising manager.
pub fn read_admitted_connection_file(
    path: &Path,
    expected_owner: Option<u64>,
    admitted_scope: Option<&str>,
) -> Result<ClientConfig, String> {
    let config = read_connection_file_for_owner(path, expected_owner)?;
    if admitted_scope.is_some_and(|expected| expected != connection_scope_sha256(&config)) {
        return Err("external storage connection scope changed after admission".into());
    }
    Ok(config)
}

/// Validate the runtime connection parameters and fingerprint its backend,
/// owner and tenant without contacting the storage authority.
pub fn validated_connection_scope_sha256(
    path: &Path,
    expected_owner: u64,
) -> Result<String, String> {
    let config = read_connection_file_for_owner(path, Some(expected_owner))?;
    crate::client::validate_config(&config).map_err(|error| error.message)?;
    if config.capabilities().uses_sql_sidecar_transport {
        crate::sql_session::SqlConnector::token_for_config(&config)
            .map_err(|error| error.message)?;
    }
    Ok(connection_scope_sha256(&config))
}

/// Check the same local connection parameters required by the runtime client.
pub fn validate_connection_file_for_owner(path: &Path, expected_owner: u64) -> Result<(), String> {
    validated_connection_scope_sha256(path, expected_owner).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    fn write_json(dir: &Path, name: &str, body: &Value) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, serde_json::to_string_pretty(body).unwrap()).unwrap();
        path
    }

    #[test]
    fn runtime_connection_checks_the_admitted_scope_on_each_open() {
        let root = tempfile::tempdir().unwrap();
        let path = write_json(
            root.path(),
            "external.json",
            &json!({
                "port": 18443, "tenantId": 1, "token": "a".repeat(32),
            }),
        );
        let scope = validated_connection_scope_sha256(&path, 7).unwrap();
        write_json(
            root.path(),
            "external.json",
            &json!({
                "port": 18444, "ownerId": 7, "tenantId": 1, "token": "b".repeat(32),
            }),
        );
        let refreshed = read_admitted_connection_file(&path, Some(7), Some(&scope)).unwrap();
        assert_eq!(refreshed.port, 18444);

        write_json(
            root.path(),
            "external.json",
            &json!({
                "port": 18444, "ownerId": 7, "tenantId": 2, "token": "b".repeat(32),
            }),
        );
        assert_eq!(
            read_admitted_connection_file(&path, Some(7), Some(&scope)).unwrap_err(),
            "external storage connection scope changed after admission",
        );
    }

    #[test]
    fn parses_valid_tofudb_sqlite_and_postgres_connection_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hex = "0123456789abcdef".repeat(4);

        // TofuDB with hex token, aliases, unixSocket, IPv6 loopback.
        let tofudb_path = write_json(
            dir.path(),
            "tofudb.json",
            &json!({
                "host": "::1",
                "port": 15432,
                "protocol": "storage.v2",
                "ownerId": 42,
                "tenantId": 9,
                "token_hex": hex,
                "unixSocket": "  /tmp/tofu.sock  "
            }),
        );
        let cfg = read_connection_file(&tofudb_path).expect("valid tofudb config");
        assert_eq!(cfg.backend, StorageBackend::TofuDb);
        assert_eq!(cfg.host, "::1");
        assert_eq!(cfg.port, 15432);
        assert_eq!(cfg.owner_id, 42);
        assert_eq!(cfg.tenant_id, Some(9));
        assert_eq!(cfg.secret.len(), 32);
        assert_eq!(cfg.secret[0], 0x01);
        assert_eq!(cfg.secret[1], 0x23);
        assert_eq!(cfg.unix_socket, Some(PathBuf::from("/tmp/tofu.sock")));

        // Legacy TofuDB document without owner_user_id accepts expected_owner fallback.
        let legacy_path = write_json(
            dir.path(),
            "legacy.json",
            &json!({
                "port": 15433,
                "protocol": 2,
                "authToken": "raw-secret-token-of-at-least-32-bytes"
            }),
        );
        let legacy =
            read_connection_file_for_owner(&legacy_path, Some(77)).expect("legacy fallback");
        assert_eq!(legacy.host, "127.0.0.1");
        assert_eq!(legacy.owner_id, 77);
        assert_eq!(legacy.tenant_id, None);
        assert_eq!(legacy.secret, b"raw-secret-token-of-at-least-32-bytes");

        // SQLite and Postgres require the SQL sidecar protocol.
        for (backend_name, expected_backend) in [
            ("sqlite", StorageBackend::Sqlite),
            ("postgres", StorageBackend::Postgres),
        ] {
            let path = write_json(
                dir.path(),
                &format!("{backend_name}.json"),
                &json!({
                    "host": "localhost",
                    "port": 15500,
                    "backend": backend_name,
                    "protocol": crate::sql_session::protocol(),
                    "owner_user_id": 5,
                    "tenant_id": null,
                    "token": "0123456789abcdef0123456789abcdef",
                    "unix_socket": ""
                }),
            );
            let parsed = read_connection_file(&path).expect("sql config");
            assert_eq!(parsed.backend, expected_backend);
            assert_eq!(parsed.owner_id, 5);
            assert_eq!(parsed.tenant_id, None);
            assert_eq!(parsed.unix_socket, None);
        }
    }

    #[test]
    fn refuses_missing_malformed_and_semantically_invalid_connection_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        let missing_err = read_connection_file(&dir.path().join("nope.json")).unwrap_err();
        assert!(
            missing_err.starts_with("failed reading storage config "),
            "{missing_err}"
        );

        let bad_json = dir.path().join("corrupt.json");
        fs::write(&bad_json, "{not-valid-json").unwrap();
        let json_err = read_connection_file(&bad_json).unwrap_err();
        assert!(
            json_err.starts_with("invalid storage config JSON:"),
            "{json_err}"
        );

        let cases: Vec<(&str, Value, Option<u64>, &str)> = vec![
            (
                "non_loopback",
                json!({"host": "192.168.1.5", "port": 1000, "owner_user_id": 1, "token": "abc"}),
                None,
                "storage config host must be loopback, got \"192.168.1.5\"",
            ),
            (
                "zero_port",
                json!({"port": 0, "owner_user_id": 1, "token": "abc"}),
                None,
                "storage config requires positive port",
            ),
            (
                "overflow_port",
                json!({"port": 70000, "owner_user_id": 1, "token": "abc"}),
                None,
                "storage config requires positive port",
            ),
            (
                "owner_mismatch",
                json!({"port": 1000, "owner_user_id": 2, "token": "abc"}),
                Some(1),
                "storage config owner does not match the configured owner",
            ),
            (
                "protocol_mismatch",
                json!({"port": 1000, "backend": "sqlite", "protocol": "storage.v2", "owner_user_id": 1, "token": "abc"}),
                None,
                "storage config backend and wire protocol do not match",
            ),
            (
                "sqlite_missing_owner_even_with_expected",
                json!({"port": 1000, "backend": "sqlite", "protocol": crate::sql_session::protocol(), "token": "abc"}),
                Some(1),
                "storage config requires positive owner_user_id/ownerId",
            ),
            (
                "zero_tenant",
                json!({"port": 1000, "owner_user_id": 1, "tenant_id": 0, "token": "abc"}),
                None,
                "storage config requires a positive tenant ID",
            ),
            (
                "missing_token",
                json!({"port": 1000, "owner_user_id": 1}),
                None,
                "storage config requires token, authToken, or token_hex",
            ),
            (
                "odd_hex",
                json!({"port": 1000, "owner_user_id": 1, "token_hex": "abc"}),
                None,
                "token_hex must be non-empty even-length hex",
            ),
            (
                "empty_hex",
                json!({"port": 1000, "owner_user_id": 1, "token_hex": ""}),
                None,
                "token_hex must be non-empty even-length hex",
            ),
            (
                "bad_hex_digit",
                json!({"port": 1000, "owner_user_id": 1, "token_hex": "zzzz"}),
                None,
                "invalid hex digit in token_hex",
            ),
        ];

        for (name, body, expected_owner, expected_err) in cases {
            let path = write_json(dir.path(), &format!("{name}.json"), &body);
            let err = read_connection_file_for_owner(&path, expected_owner).unwrap_err();
            assert_eq!(err, expected_err, "case {name}");
        }
    }

    #[test]
    fn configured_scope_defaults_missing_values_and_refuses_invalid_ids() {
        assert_eq!(parse_configured_scope_id(None), Some(1));
        assert_eq!(parse_configured_scope_id(Some(" ")), Some(1));
        assert_eq!(parse_configured_scope_id(Some(" 7 ")), Some(7));
        assert_eq!(parse_configured_scope_id(Some("0")), None);
        assert_eq!(parse_configured_scope_id(Some("-7")), None);
        assert_eq!(parse_configured_scope_id(Some("invalid")), None);
    }

    #[test]
    fn validates_explicit_connection_identity_fields_before_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let document = json!({"port": 18765, "token": "a".repeat(32)});
        for (fields, expected) in [
            (
                json!({"ownerId": "7"}),
                "requires positive owner_user_id/ownerId",
            ),
            (
                json!({"owner_user_id": null}),
                "requires positive owner_user_id/ownerId",
            ),
            (
                json!({"ownerId": 0}),
                "requires positive owner_user_id/ownerId",
            ),
            (
                json!({"owner_user_id": 7, "ownerId": 8}),
                "owner fields disagree",
            ),
            (
                json!({"tenant_id": 9, "tenantId": 10}),
                "tenant fields disagree",
            ),
            (
                json!({"tenant_id": null, "tenantId": 10}),
                "tenant fields disagree",
            ),
            (json!({"host": false}), "host must be a string"),
            (json!({"backend": null}), "backend must be a string"),
        ] {
            let mut config = document.clone();
            config
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let path = write_json(dir.path(), "configured.json", &config);
            let error = validate_connection_file_for_owner(&path, 7).unwrap_err();
            assert!(error.contains(expected), "{fields}: {error}");
        }

        let mut config = document;
        config["owner_user_id"] = json!(7);
        config["ownerId"] = json!(7);
        config["tenant_id"] = json!(9);
        config["tenantId"] = json!(9);
        let path = write_json(dir.path(), "matching.json", &config);
        let selected = read_connection_file_for_owner(&path, Some(7)).unwrap();
        assert_eq!(selected.owner_id, 7);
        assert_eq!(selected.tenant_id, Some(9));
    }

    #[test]
    fn validates_the_runtime_configuration_without_opening_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = write_json(
            dir.path(),
            "legacy.json",
            &json!({"port": 1000, "token": "a".repeat(32)}),
        );
        validate_connection_file_for_owner(&legacy, 7).unwrap();

        let mut sql = json!({
            "backend": "sqlite", "protocol": crate::sql_session::protocol(),
            "port": 1000, "ownerId": 7, "token": "a".repeat(32)
        });
        let connection = write_json(dir.path(), "sql.json", &sql);
        validate_connection_file_for_owner(&connection, 7).unwrap();
        sql["tenantId"] = json!(1);
        let connection = write_json(dir.path(), "scoped-sql.json", &sql);
        let error = validate_connection_file_for_owner(&connection, 7).unwrap_err();
        assert!(error.contains("Tenant-scoped SQL Sidecar sessions"));
    }

    #[cfg(unix)]
    #[test]
    fn reads_a_symlink_to_a_regular_document_and_refuses_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let document = write_json(
            dir.path(),
            "authority.json",
            &json!({"port": 1000, "ownerId": 1, "token": "a".repeat(32)}),
        );
        let link = dir.path().join("selected.json");
        std::os::unix::fs::symlink(document, &link).unwrap();
        validate_connection_file_for_owner(&link, 1).unwrap();
        let error = validate_connection_file_for_owner(dir.path(), 1).unwrap_err();
        assert!(error.contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_unreadable_permission_connection_file() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses mode 0o000 read checks on Unix.
        let uid = std::fs::metadata("/proc/self")
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::uid(&m));
        if uid == Some(0) {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_json(
            dir.path(),
            "locked.json",
            &json!({"port": 1000, "owner_user_id": 1, "token": "abc"}),
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let err = read_connection_file(&path).unwrap_err();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            err.starts_with("failed reading storage config "),
            "expected permission failure, got: {err}"
        );
    }
}
