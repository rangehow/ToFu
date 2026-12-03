//! Pure-Rust native archive/image policy validation and worker envelope framing.
//!
//! Mirrors the pure-domain validation logic of `lib/agent_core/native_artifact.py`,
//! `lib/agent_core/native_image.py`, and `lib/agent_core/native_worker_pool.py`.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::limits::parse_exact_u64;
use crate::CoreError;

fn cfg_err(msg: impl Into<String>) -> CoreError {
    CoreError::typed("NativeConfigurationError", msg)
}

fn archive_err(msg: &str) -> CoreError {
    cfg_err(format!("native archive {msg}"))
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a shared native image or executable pin configuration.
pub fn validate_pin_identity(
    path_is_absolute: bool,
    sha256: Option<&str>,
    application_version: Option<&str>,
    require_version: bool,
    error_message: &str,
) -> Result<(), CoreError> {
    if !path_is_absolute
        || sha256.is_none_or(|s| !is_valid_sha256_hex(s))
        || (require_version && application_version.is_none_or(str::is_empty))
    {
        return Err(cfg_err(error_message));
    }
    Ok(())
}

/// Validate `inspect_archive` invocation arguments.
pub fn validate_archive_inspect_params(
    image_member: &str,
    library_members: &[String],
    verify_run: bool,
    seal_image: bool,
    archive_sha256: Option<&Value>,
) -> Result<(), CoreError> {
    let allowed =
        image_member == "bin/tofu-native" || library_members.iter().any(|m| m == image_member);
    if !allowed {
        return Err(archive_err("image member unsupported"));
    }
    if verify_run && image_member != "bin/tofu-native" {
        return Err(archive_err("self-check requires executable image"));
    }
    if verify_run && !seal_image {
        return Err(archive_err("self-check requires sealed image"));
    }
    if let Some(pin) = archive_sha256 {
        if !pin.is_null() {
            let valid = pin.as_str().is_some_and(is_valid_sha256_hex);
            if !valid {
                return Err(archive_err("pin must be SHA-256"));
            }
        }
    }
    Ok(())
}

/// Validate archive manifest, member inventory/checksums, optional library extensions,
/// and build/protocol/target invariants.
#[allow(clippy::too_many_arguments)]
pub fn validate_archive_manifest_and_inventory(
    records: &Map<String, Value>,
    metadata: &Map<String, Value>,
    spec: &Map<String, Value>,
    stdio_contract: &str,
    extensions: &[Value],
    seal_image: bool,
    image_member: &str,
    application_version: Option<&str>,
) -> Result<Value, CoreError> {
    let manifest = metadata
        .get("manifest.json")
        .and_then(Value::as_object)
        .ok_or_else(|| archive_err("manifest invalid"))?;
    let archive_format = spec
        .get("archive_format")
        .and_then(Value::as_str)
        .unwrap_or("");
    if manifest.get("format").and_then(Value::as_str) != Some(archive_format) {
        return Err(archive_err("manifest invalid"));
    }
    let members = manifest
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| archive_err("member inventory differs"))?;
    let mut expected_names: HashSet<&str> = members.keys().map(String::as_str).collect();
    expected_names.insert("manifest.json");
    let record_names: HashSet<&str> = records.keys().map(String::as_str).collect();
    if record_names != expected_names {
        return Err(archive_err("member inventory differs"));
    }
    for (name, val) in members {
        let Some(vobj) = val.as_object() else {
            return Err(archive_err("member checksum differs"));
        };
        let Some(bytes_v) = vobj.get("bytes") else {
            return Err(archive_err("member checksum differs"));
        };
        if parse_exact_u64(bytes_v).is_none() || records.get(name) != Some(val) {
            return Err(archive_err("member checksum differs"));
        }
    }
    let required_ok = spec
        .get("required_members")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .all(|m| m.as_str().is_some_and(|s| records.contains_key(s)))
        });
    let bin_bytes = records
        .get("bin/tofu-native")
        .and_then(Value::as_object)
        .and_then(|o| o.get("bytes"))
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    if !required_ok || bin_bytes < 4 {
        return Err(archive_err("required member missing"));
    }

    let mut all_lib_members: HashSet<String> = HashSet::new();
    let mut declared_libs: HashSet<String> = HashSet::new();
    for ext in extensions {
        let Some(eo) = ext.as_object() else {
            continue;
        };
        let member = eo.get("member").and_then(Value::as_str).unwrap_or("");
        let contract_member = eo
            .get("contract_member")
            .and_then(Value::as_str)
            .unwrap_or("");
        let label = eo.get("label").and_then(Value::as_str).unwrap_or("library");
        let expected = eo.get("expected").unwrap_or(&Value::Null);
        all_lib_members.insert(member.to_owned());
        if !records.contains_key(contract_member) {
            continue;
        }
        let mbytes = records
            .get(member)
            .and_then(Value::as_object)
            .and_then(|o| o.get("bytes"))
            .and_then(parse_exact_u64)
            .unwrap_or(0);
        if !records.contains_key(member)
            || mbytes < 4
            || metadata.get(contract_member) != Some(expected)
        {
            return Err(archive_err(&format!("{label} extension differs")));
        }
        declared_libs.insert(member.to_owned());
    }
    let present_libs: HashSet<String> = all_lib_members
        .into_iter()
        .filter(|m| records.contains_key(m))
        .collect();
    if present_libs != declared_libs {
        return Err(archive_err("library extension contract missing"));
    }
    if seal_image && !records.contains_key(image_member) {
        return Err(archive_err("selected image member missing"));
    }

    let build = manifest.get("build").and_then(Value::as_object);
    let target = manifest.get("target").and_then(Value::as_str);
    let supported_targets: Vec<&str> = spec
        .get("supported_targets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let build_format = spec
        .get("build_format")
        .and_then(Value::as_str)
        .unwrap_or("");
    let contract_version = spec.get("contract_version");
    let stdio_doc = metadata
        .get("contracts/native_agent_stdio_v1.schema.json")
        .and_then(Value::as_object);
    let artifact_doc = metadata
        .get("contracts/native_runtime_artifact_v1.json")
        .and_then(Value::as_object);

    let valid_build = match (build, target, stdio_doc, artifact_doc) {
        (Some(b), Some(t), Some(sd), Some(ad)) => {
            let expected_arch = t.split('-').next().unwrap_or("");
            let app_ver = b.get("application_version").and_then(Value::as_str);
            b.get("format").and_then(Value::as_str) == Some(build_format)
                && supported_targets.contains(&t)
                && b.get("target_os").and_then(Value::as_str) == Some("linux")
                && app_ver.is_some_and(|s| !s.is_empty())
                && b.get("target_arch").and_then(Value::as_str) == Some(expected_arch)
                && b.get("stdio_contract").and_then(Value::as_str) == Some(stdio_contract)
                && sd.get("$id").and_then(Value::as_str) == Some(stdio_contract)
                && ad.get("contract_version") == contract_version
                && application_version.is_none_or(|v| app_ver == Some(v))
        }
        _ => false,
    };
    if !valid_build {
        return Err(archive_err("version/protocol/target differs"));
    }
    Ok(Value::Object(manifest.clone()))
}

/// Validate archive self-check outputs against the manifest's build block.
pub fn validate_archive_self_check(
    results: &Map<String, Value>,
    build: &Value,
) -> Result<(), CoreError> {
    let all_objects = results.values().all(Value::is_object);
    let build_match = results.get("build-info") == Some(build);
    let session_ok = results
        .get("check-session")
        .and_then(Value::as_object)
        .and_then(|o| o.get("invariants_satisfied"))
        == Some(&Value::Bool(true));
    let gw_ok = results
        .get("check-tool-gateway")
        .and_then(Value::as_object)
        .and_then(|o| o.get("default_deny"))
        == Some(&Value::Bool(true));
    if !all_objects || !build_match || !session_ok || !gw_ok {
        return Err(archive_err("identity/runtime gate failed"));
    }
    Ok(())
}

/// Validate installed executable self-check outputs.
pub fn validate_executable_self_check(
    results: &Map<String, Value>,
    build_format: &str,
    application_version: &str,
    stdio_contract: &str,
    host_os: &str,
    host_arch: Option<&str>,
) -> Result<(), CoreError> {
    let build = results.get("build-info").and_then(Value::as_object);
    let all_objects = results.values().all(Value::is_object);
    let ok = host_os == "Linux"
        && host_arch.is_some()
        && all_objects
        && build.is_some_and(|b| {
            b.get("format").and_then(Value::as_str) == Some(build_format)
                && b.get("application_version").and_then(Value::as_str) == Some(application_version)
                && b.get("stdio_contract").and_then(Value::as_str) == Some(stdio_contract)
                && b.get("target_os").and_then(Value::as_str) == Some("linux")
                && b.get("target_arch").and_then(Value::as_str) == host_arch
        })
        && results
            .get("check-session")
            .and_then(Value::as_object)
            .and_then(|o| o.get("invariants_satisfied"))
            == Some(&Value::Bool(true))
        && results
            .get("check-tool-gateway")
            .and_then(Value::as_object)
            .and_then(|o| o.get("default_deny"))
            == Some(&Value::Bool(true));
    if !ok {
        return Err(cfg_err(
            "native executable version/target/runtime gate failed",
        ));
    }
    Ok(())
}

/// Validate persistent native worker envelope authority & exact schema.
pub fn validate_worker_envelope(
    value: &Value,
    worker_contract: &str,
    expected_kind: &str,
    expected_owner: u64,
    expected_sequence: u64,
    extra_keys: &[String],
) -> Result<(), CoreError> {
    let err = || {
        CoreError::typed(
            "NativeProcessError",
            "native worker envelope authority differs",
        )
    };
    let obj = value.as_object().ok_or_else(err)?;
    let mut expected: HashSet<&str> = ["version", "type", "owner_user_id", "sequence"]
        .into_iter()
        .collect();
    for k in extra_keys {
        expected.insert(k.as_str());
    }
    let actual: HashSet<&str> = obj.keys().map(String::as_str).collect();
    if actual != expected
        || obj.get("version").and_then(Value::as_str) != Some(worker_contract)
        || obj.get("type").and_then(Value::as_str) != Some(expected_kind)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(expected_owner)
        || obj.get("sequence").and_then(parse_exact_u64) != Some(expected_sequence)
    {
        return Err(err());
    }
    Ok(())
}

/// Build one canonical compact JSON worker wire envelope.
pub fn build_worker_wire_frame(
    worker_contract: &str,
    kind: &str,
    owner: u64,
    sequence: u64,
    body: Option<&Value>,
) -> Result<String, CoreError> {
    let mut obj = Map::new();
    obj.insert("version".into(), Value::String(worker_contract.to_owned()));
    obj.insert("type".into(), Value::String(kind.to_owned()));
    obj.insert("owner_user_id".into(), Value::from(owner));
    obj.insert("sequence".into(), Value::from(sequence));
    if let Some(b) = body {
        let field = if kind == "worker_run" {
            "configuration"
        } else {
            "frame"
        };
        obj.insert(field.into(), b.clone());
    }
    let mut encoded = serde_json::to_string(&Value::Object(obj))
        .map_err(|e| CoreError::value(format!("worker wire encode failed: {e}")))?;
    encoded.push('\n');
    Ok(encoded)
}

/// Bounded JSON frame encoding matching `NativeProcessClient._encode`.
pub fn encode_bounded_frame(value: &Value, limit: usize) -> Result<String, CoreError> {
    fn int_bit_length(val: &serde_json::Number) -> Option<usize> {
        if let Some(u) = val.as_u64() {
            Some(if u == 0 {
                0
            } else {
                64 - u.leading_zeros() as usize
            })
        } else if let Some(i) = val.as_i64() {
            let abs = i.unsigned_abs();
            Some(if abs == 0 {
                0
            } else {
                64 - abs.leading_zeros() as usize
            })
        } else {
            None
        }
    }

    fn check_depth_and_bounds(
        val: &Value,
        limit: usize,
        depth: usize,
        lower: &mut usize,
    ) -> Result<(), CoreError> {
        if depth > 128 {
            return Err(cfg_err("native frame structure exceeded its budget"));
        }
        *lower += 1;
        match val {
            Value::String(s) => {
                let len = s.chars().count();
                *lower += len;
                if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
                if len > limit {
                    return Err(cfg_err("native frame string exceeded its budget"));
                }
            }
            Value::Number(n) => {
                if let Some(bits) = int_bit_length(n) {
                    *lower += (bits.saturating_sub(1) / 4).saturating_sub(1);
                    if *lower > limit {
                        return Err(cfg_err("native frame structure exceeded its budget"));
                    }
                    if bits > limit.saturating_mul(4) {
                        return Err(cfg_err("native frame integer exceeded its budget"));
                    }
                } else if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
            }
            Value::Array(arr) => {
                if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
                for item in arr {
                    check_depth_and_bounds(item, limit, depth + 1, lower)?;
                }
            }
            Value::Object(map) => {
                if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
                for (k, v) in map {
                    if depth + 1 > 128 {
                        return Err(cfg_err("native frame structure exceeded its budget"));
                    }
                    let klen = k.chars().count();
                    *lower += 1 + klen;
                    if *lower > limit {
                        return Err(cfg_err("native frame structure exceeded its budget"));
                    }
                    if klen > limit {
                        return Err(cfg_err("native frame string exceeded its budget"));
                    }
                    check_depth_and_bounds(v, limit, depth + 1, lower)?;
                }
            }
            _ => {
                if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
            }
        }
        Ok(())
    }
    let mut lower = 0usize;
    check_depth_and_bounds(value, limit, 1, &mut lower)?;
    let encoded =
        serde_json::to_string(value).map_err(|_| cfg_err("native frame cannot be encoded"))?;
    if encoded.len() > limit {
        return Err(cfg_err("native frame byte budget exceeded"));
    }
    Ok(format!("{encoded}\n"))
}

// ── Extended archive / image / token-count validators ────────────────

pub fn compute_gzip_limit(
    max_unpacked: u64,
    max_metadata: u64,
    max_members: u64,
    blocksize: u64,
    recordsize: u64,
) -> u64 {
    max_unpacked
        .saturating_add(max_metadata)
        .saturating_add(
            max_members
                .saturating_mul(3)
                .saturating_add(2)
                .saturating_mul(blocksize),
        )
        .saturating_add(recordsize)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_archive_member_entry(
    name: &str,
    is_file: bool,
    is_sparse: bool,
    already_seen: bool,
    size: i64,
    records_count: usize,
    max_members: usize,
    total_before: u64,
    max_unpacked: u64,
    is_image_member: bool,
    binary_bytes: u64,
    retain: bool,
    max_metadata: u64,
) -> Result<u64, CoreError> {
    let bad_path =
        name.starts_with('/') || name.split('/').any(|part| matches!(part, "" | "." | ".."));
    if !is_file || is_sparse || already_seen || bad_path || size < 0 || records_count >= max_members
    {
        return Err(archive_err("member invalid"));
    }
    let size_u64 = size as u64;
    let total_after = total_before.saturating_add(size_u64);
    if total_after > max_unpacked {
        return Err(archive_err("unpacked byte bound exceeded"));
    }
    if is_image_member && size_u64 > binary_bytes {
        return Err(archive_err("executable byte budget exceeded"));
    }
    if retain && size_u64 > max_metadata {
        return Err(archive_err("metadata byte bound exceeded"));
    }
    Ok(total_after)
}

pub fn validate_library_params(
    archive_sha256: Option<&Value>,
    application_version: &Value,
    binary_bytes: &Value,
    max_unpacked: u64,
) -> Result<(), CoreError> {
    if archive_sha256.is_none_or(Value::is_null) {
        return Err(archive_err("trusted checksum required"));
    }
    if application_version.as_str().is_none_or(str::is_empty) {
        return Err(archive_err("expected version required"));
    }
    let bb = parse_exact_u64(binary_bytes);
    if bb.is_none_or(|n| n < 4 || n > max_unpacked) {
        return Err(archive_err("library byte budget invalid"));
    }
    Ok(())
}

pub fn validate_host_target(
    target_arch: Option<&str>,
    host_os: &str,
    host_machine: &str,
) -> Result<(), CoreError> {
    let host = match host_machine {
        "x86_64" => Some("x86_64"),
        "aarch64" => Some("aarch64"),
        _ => None,
    };
    if host_os != "Linux" || target_arch != host || host.is_none() {
        return Err(archive_err("target does not match host"));
    }
    Ok(())
}

pub fn validate_library_manifest(
    manifest_files: &[String],
    contract_member: &str,
    target_arch: Option<&str>,
    host_os: &str,
    host_machine: &str,
) -> Result<(), CoreError> {
    if !manifest_files.iter().any(|f| f == contract_member) {
        return Err(archive_err("selected library extension missing"));
    }
    validate_host_target(target_arch, host_os, host_machine)
}

pub fn validate_duplicate_request(
    stage: &str,
    closed: bool,
    binary_bytes: &Value,
    image_size: Option<u64>,
) -> Result<(), CoreError> {
    match stage {
        "pre" => {
            if closed || parse_exact_u64(binary_bytes).is_none_or(|n| n == 0) {
                return Err(cfg_err(
                    "shared native image is closed or client bound is invalid",
                ));
            }
            Ok(())
        }
        "post" => {
            if closed {
                return Err(cfg_err("shared native image is closing"));
            }
            let bb = parse_exact_u64(binary_bytes).unwrap_or(0);
            if image_size.is_some_and(|sz| sz > bb) {
                return Err(cfg_err("shared native image exceeds client binary bound"));
            }
            Ok(())
        }
        _ => Err(cfg_err("shared native image request stage invalid")),
    }
}

pub fn resolve_library_extension(
    extension_name: &str,
    closed: bool,
    declared_contracts: Option<&[String]>,
    contract_member: Option<&str>,
) -> Result<(), CoreError> {
    if !matches!(
        extension_name,
        "optional_token_count" | "optional_flow" | "optional_html_projection"
    ) {
        return Err(cfg_err("shared native library extension unsupported"));
    }
    if closed {
        return Err(cfg_err("shared native image is closed"));
    }
    if let (Some(declared), Some(cm)) = (declared_contracts, contract_member) {
        if !declared.iter().any(|d| d == cm) {
            return Err(cfg_err("native archive selected library extension missing"));
        }
    }
    Ok(())
}

pub fn token_count_resolve_encoding(
    encoding: &Value,
    encodings_spec: &Map<String, Value>,
) -> Result<Value, CoreError> {
    let key = match encoding.as_str() {
        Some("cl100k_base") => "CL100K",
        Some("o200k_base") => "O200K",
        _ => return Err(CoreError::value("unsupported native token encoding")),
    };
    encodings_spec
        .get(key)
        .cloned()
        .ok_or_else(|| CoreError::value("unsupported native token encoding"))
}

pub fn token_count_check_status(status: u64, status_spec: &Map<String, Value>) -> Value {
    let ok_code = status_spec.get("OK").and_then(Value::as_u64);
    if ok_code == Some(status) {
        return serde_json::json!({ "ok": true });
    }
    let name = status_spec
        .iter()
        .find(|(_, v)| v.as_u64() == Some(status))
        .map(|(k, _)| k.as_str())
        .unwrap_or("UNKNOWN");
    serde_json::json!({
        "ok": false,
        "error": format!("native token count failed: {name}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worker_envelope_and_pin_validation() {
        let env = json!({
            "version": "v1",
            "type": "worker_ready",
            "owner_user_id": 7,
            "sequence": 0,
            "cached_encodings": 0,
        });
        assert!(validate_worker_envelope(
            &env,
            "v1",
            "worker_ready",
            7,
            0,
            &["cached_encodings".into()]
        )
        .is_ok());
        assert!(validate_worker_envelope(
            &env,
            "v1",
            "worker_ready",
            8,
            0,
            &["cached_encodings".into()]
        )
        .is_err());

        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(!is_valid_sha256_hex("short"));
    }
}
