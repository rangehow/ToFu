//! Android / embedded local kernel launch contract (`TOFU_LOCAL_KERNEL=1`).
//!
//! Implements the launch protocol verified by `KernelProcess.kt::LaunchProtocol`
//! and documented in `docs/ANDROID_LOCAL_KERNEL.md`:
//! - read a single `tofu_admin_<64 lowercase hex>\n` line from stdin before bind;
//! - reject missing/invalid secrets with a typed [`ConfigError`] (exit status 2)
//!   without ever echoing the supplied value;
//! - bind strictly on loopback (`127.0.0.1`) with private auth mode forced;
//! - keep all startup logs on stderr and print exactly one JSON line on stdout
//!   once bound: `{"event":"listening","host":"127.0.0.1","port":<port>,"pid":<pid>}`.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;

use serde_json::{json, Map};
use tofu_bytes_util::sha256_hex;
use tofu_front_host::auth::{ADMIN_SCOPE, PERSONAL_USER_ID};
use tofu_storage_client::StorageV2Client;

use crate::config::ConfigError;

/// Environment flag activating the Android / embedded local kernel contract.
pub const LOCAL_KERNEL_ENV: &str = "TOFU_LOCAL_KERNEL";
/// Required prefix for the per-install secret read on stdin.
pub const LOCAL_KERNEL_SECRET_PREFIX: &str = "tofu_admin_";
/// Exact length of the lowercase hexadecimal secret suffix (256 bits).
pub const LOCAL_KERNEL_SECRET_HEX_LEN: usize = 64;
/// Exact character length of a valid local kernel secret.
pub const LOCAL_KERNEL_SECRET_LEN: usize =
    LOCAL_KERNEL_SECRET_PREFIX.len() + LOCAL_KERNEL_SECRET_HEX_LEN;
/// Upper bound on bytes read from stdin for the single secret line
/// (`tofu_admin_` + 64 hex + CRLF + small safety margin).
const MAX_STDIN_SECRET_LINE_BYTES: u64 = 256;
/// Prefix display length matching `routes/credentials.rs::TOKEN_PREFIX_DISPLAY_LEN`.
const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;

/// Returns `true` when `TOFU_LOCAL_KERNEL` is explicitly enabled in the environment.
pub fn is_local_kernel_env() -> bool {
    std::env::var(LOCAL_KERNEL_ENV).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Validate a raw secret line read from stdin.
///
/// Strips a single trailing `\n` (and optional preceding `\r`), then verifies
/// the exact `tofu_admin_<64 lowercase hex>` format without echoing the input.
pub fn validate_secret_line(raw: &str) -> Result<String, ConfigError> {
    let without_lf = raw.strip_suffix('\n').unwrap_or(raw);
    let candidate = without_lf.strip_suffix('\r').unwrap_or(without_lf);
    let Some(hex_part) = candidate.strip_prefix(LOCAL_KERNEL_SECRET_PREFIX) else {
        return Err(ConfigError::InvalidLocalKernelSecret);
    };
    if hex_part.len() != LOCAL_KERNEL_SECRET_HEX_LEN
        || !hex_part
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ConfigError::InvalidLocalKernelSecret);
    }
    Ok(candidate.to_owned())
}

/// Read and validate the single per-install secret line from an arbitrary reader.
pub fn read_secret_from_reader<R: Read>(reader: R) -> Result<String, ConfigError> {
    let mut limited = BufReader::new(reader.take(MAX_STDIN_SECRET_LINE_BYTES));
    let mut line = String::new();
    let bytes = limited
        .read_line(&mut line)
        .map_err(|_| ConfigError::InvalidLocalKernelSecret)?;
    if bytes == 0 {
        return Err(ConfigError::InvalidLocalKernelSecret);
    }
    validate_secret_line(&line)
}

/// Read and validate the single per-install secret line from process stdin.
pub fn read_secret_from_stdin() -> Result<String, ConfigError> {
    let stdin = std::io::stdin();
    let locked = stdin.lock();
    read_secret_from_reader(locked)
}

/// Validate that the local kernel listener is strictly bound to IPv4 loopback (`127.0.0.1`).
pub fn validate_loopback_listen(listen: SocketAddr) -> Result<(), ConfigError> {
    match listen.ip() {
        std::net::IpAddr::V4(ip) if ip == std::net::Ipv4Addr::LOCALHOST => Ok(()),
        _ => Err(ConfigError::LocalKernelNonLoopback(listen)),
    }
}

/// Format the single stdout JSON listening announcement matching
/// `KernelProcess.kt::LaunchProtocol.parseListening`.
pub fn format_listening_record(port: u16, pid: u32) -> String {
    format!(r#"{{"event":"listening","host":"127.0.0.1","port":{port},"pid":{pid}}}"#)
}

/// Persist the SHA-256 hash of the stdin install secret into storage via
/// `credential.create_if_owner_empty` when the owner has no credentials yet.
/// Never writes `.first_run_token` and never mints a separate random token.
pub(crate) fn persist_install_secret_if_owner_empty(
    client: &StorageV2Client,
    secret: &str,
    owner_user_id: Option<u64>,
) -> Result<bool, String> {
    let owner = owner_user_id
        .and_then(|id| i64::try_from(id).ok())
        .filter(|id| *id > 0)
        .unwrap_or(PERSONAL_USER_ID);
    let secret_hash = sha256_hex(secret.as_bytes());
    let credential_id = format!("k_lk_{}", &secret_hash[..16]);
    let prefix: String = secret.chars().take(TOKEN_PREFIX_DISPLAY_LEN).collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(owner));
    payload.insert("tenant_id".to_owned(), json!(""));
    payload.insert("credential_id".to_owned(), json!(credential_id));
    payload.insert("name".to_owned(), json!("local-kernel"));
    payload.insert("prefix".to_owned(), json!(prefix));
    payload.insert("secret_hash".to_owned(), json!(secret_hash));
    payload.insert("scopes".to_owned(), json!([ADMIN_SCOPE]));
    payload.insert("rate_limit_rpm".to_owned(), json!(0));
    payload.insert("rate_limit_tpd".to_owned(), json!(0));
    payload.insert("created_at".to_owned(), json!(now));
    payload.insert("metadata".to_owned(), json!({"origin": "local_kernel"}));
    let command_id = format!("credential.create_if_owner_empty:{credential_id}");
    match client.command(
        "credential.create_if_owner_empty",
        Some(&payload),
        Some(&command_id),
        None,
    ) {
        Ok(serde_json::Value::Null) => Ok(false),
        Ok(_) => Ok(true),
        Err(error) => Err(format!("{}: {}", error.code, error.message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_validation_accepts_exact_64_lowercase_hex_and_rejects_malformed() {
        let valid = format!("tofu_admin_{}", "0123456789abcdef".repeat(4));
        assert_eq!(validate_secret_line(&format!("{valid}\n")).unwrap(), valid);
        assert_eq!(
            validate_secret_line(&format!("{valid}\r\n")).unwrap(),
            valid
        );
        assert_eq!(validate_secret_line(&valid).unwrap(), valid);

        // Missing / empty
        assert_eq!(
            read_secret_from_reader(&b""[..]).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        // Wrong prefix
        assert_eq!(
            validate_secret_line(&format!("tofu_live_{}", "a".repeat(64))).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        // Uppercase hex rejected per launch contract (`[0-9a-f]{64}`)
        assert_eq!(
            validate_secret_line(&format!("tofu_admin_{}", "A".repeat(64))).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        // Short / long
        assert_eq!(
            validate_secret_line(&format!("tofu_admin_{}", "a".repeat(63))).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        assert_eq!(
            validate_secret_line(&format!("tofu_admin_{}", "a".repeat(65))).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        // Leading/trailing space rejected
        assert_eq!(
            validate_secret_line(&format!(" {valid}\n")).unwrap_err(),
            ConfigError::InvalidLocalKernelSecret
        );
        // Error message never echoes secret
        let err_msg = ConfigError::InvalidLocalKernelSecret.to_string();
        assert!(!err_msg.contains("0123456789abcdef"));
    }

    #[test]
    fn listening_record_matches_android_launch_protocol_contract() {
        let line = format_listening_record(43567, 4242);
        assert_eq!(
            line,
            r#"{"event":"listening","host":"127.0.0.1","port":43567,"pid":4242}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["event"], "listening");
        assert_eq!(parsed["host"], "127.0.0.1");
        assert_eq!(parsed["port"], 43567);
        assert_eq!(parsed["pid"], 4242);
    }
}
