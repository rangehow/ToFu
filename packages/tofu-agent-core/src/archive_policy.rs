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
                *lower += s.chars().count();
                if *lower > limit {
                    return Err(cfg_err("native frame structure exceeded its budget"));
                }
                if s.chars().count() > limit {
                    return Err(cfg_err("native frame string exceeded its budget"));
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
                    *lower += 1 + k.chars().count();
                    if *lower > limit {
                        return Err(cfg_err("native frame structure exceeded its budget"));
                    }
                    if k.chars().count() > limit {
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
