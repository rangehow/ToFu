#![forbid(unsafe_code)]
//! `android` pure-Rust domain operations (Wave A2 vertical cutover).

pub mod debs;
pub mod elf;
pub mod payload;
pub mod proot;
pub mod rootfs_pins;
pub mod tree;

use crate::error::{RpcError, RpcResult};
use serde_json::{Map, Value};

pub const OPS: &[&str] = &[
    // debs
    "android.parse_deb822",
    "android.format_deb822",
    "android.order_status_fields",
    "android.compare_debian_versions",
    "android.version_satisfies",
    "android.parse_relations",
    "android.inrelease_sha256",
    "android.installed_from_status",
    "android.best_candidates",
    "android.resolve_closure",
    "android.path_filter_parse",
    "android.path_filter_skips",
    "android.parse_diversions",
    "android.parse_trigger_interests",
    "android.merge_status_stanzas",
    "android.plan_deb_registration",
    "android.plan_remove_installed",
    // tree
    "android.canonical_json",
    "android.normalize_path",
    "android.sha256_file",
    "android.resolve_parent",
    "android.order_tree_entries",
    "android.manifest_rows",
    "android.version_for",
    "android.import_dir",
    "android.write_pax_tar",
    "android.write_archive",
    // elf & report
    "android.inspect_elf",
    "android.elf_report",
    "android.payload_component",
    "android.verify_tofudb_elfs",
    // payload
    "android.split_requirements",
    "android.build_constraints",
    "android.drop_build_host_metadata",
    "android.installed_distributions",
    "android.require_pure",
    "android.validate_payload_lock",
    "android.remove_bytecode",
    "android.wheelhouse_requirements",
    "android.stage_payload_binaries",
    // proot
    "android.read_pins_env",
    "android.app_min_sdk",
    "android.parse_readelf_load_segments",
    "android.parse_readelf_needed",
    "android.parse_readelf_api_level",
    "android.parse_readelf_has_segment",
    "android.elf_problems",
    "android.proot_problems",
    "android.loader_problems",
    "android.format_proot_report",
    // rootfs, pins, build_runtime
    "android.pem_name",
    "android.plan_ca_certificates",
    "android.load_pins",
    "android.write_pins",
    "android.parse_checksum_line",
    "android.plan_pin_assets",
    "android.resolve_apt_updates",
    "android.rootfs_components",
    "android.assemble_runtime_index",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let sub = op.strip_prefix("android.").unwrap_or(op);
    match sub {
        // debs
        "parse_deb822" => debs::op_parse_deb822(payload),
        "format_deb822" => debs::op_format_deb822(payload),
        "order_status_fields" => debs::op_order_status_fields(payload),
        "compare_debian_versions" => debs::op_compare_debian_versions(payload),
        "version_satisfies" => debs::op_version_satisfies(payload),
        "parse_relations" => debs::op_parse_relations(payload),
        "inrelease_sha256" => debs::op_inrelease_sha256(payload),
        "installed_from_status" => debs::op_installed_from_status(payload),
        "best_candidates" => debs::op_best_candidates(payload),
        "resolve_closure" => debs::op_resolve_closure(payload),
        "path_filter_parse" => debs::op_path_filter_parse(payload),
        "path_filter_skips" => debs::op_path_filter_skips(payload),
        "parse_diversions" => debs::op_parse_diversions(payload),
        "parse_trigger_interests" => debs::op_parse_trigger_interests(payload),
        "merge_status_stanzas" => debs::op_merge_status_stanzas(payload),
        "plan_deb_registration" => debs::op_plan_deb_registration(payload),
        "plan_remove_installed" => debs::op_plan_remove_installed(payload),
        // tree
        "canonical_json" => tree::op_canonical_json(payload),
        "normalize_path" => tree::op_normalize_path(payload),
        "sha256_file" => tree::op_sha256_file(payload),
        "resolve_parent" => tree::op_resolve_parent(payload),
        "order_tree_entries" => tree::op_order_tree_entries(payload),
        "manifest_rows" => tree::op_manifest_rows(payload),
        "version_for" => tree::op_version_for(payload),
        "import_dir" => tree::op_import_dir(payload),
        "write_pax_tar" => tree::op_write_pax_tar(payload),
        "write_archive" => tree::op_write_archive(payload),
        // elf & report
        "inspect_elf" => elf::op_inspect_elf(payload),
        "elf_report" => elf::op_elf_report(payload),
        "payload_component" => elf::op_payload_component(payload),
        "verify_tofudb_elfs" => elf::op_verify_tofudb_elfs(payload),
        // payload
        "split_requirements" => payload::op_split_requirements(payload),
        "build_constraints" => payload::op_build_constraints(payload),
        "drop_build_host_metadata" => payload::op_drop_build_host_metadata(payload),
        "installed_distributions" => payload::op_installed_distributions(payload),
        "require_pure" => payload::op_require_pure(payload),
        "validate_payload_lock" => payload::op_validate_payload_lock(payload),
        "remove_bytecode" => payload::op_remove_bytecode(payload),
        "wheelhouse_requirements" => payload::op_wheelhouse_requirements(payload),
        "stage_payload_binaries" => payload::op_stage_payload_binaries(payload),
        // proot
        "read_pins_env" => proot::op_read_pins_env(payload),
        "app_min_sdk" => proot::op_app_min_sdk(payload),
        "parse_readelf_load_segments" => proot::op_parse_readelf_load_segments(payload),
        "parse_readelf_needed" => proot::op_parse_readelf_needed(payload),
        "parse_readelf_api_level" => proot::op_parse_readelf_api_level(payload),
        "parse_readelf_has_segment" => proot::op_parse_readelf_has_segment(payload),
        "elf_problems" => proot::op_elf_problems(payload),
        "proot_problems" => proot::op_proot_problems(payload),
        "loader_problems" => proot::op_loader_problems(payload),
        "format_proot_report" => proot::op_format_proot_report(payload),
        // rootfs, pins, build_runtime
        "pem_name" => rootfs_pins::op_pem_name(payload),
        "plan_ca_certificates" => rootfs_pins::op_plan_ca_certificates(payload),
        "load_pins" => rootfs_pins::op_load_pins(payload),
        "write_pins" => rootfs_pins::op_write_pins(payload),
        "parse_checksum_line" => rootfs_pins::op_parse_checksum_line(payload),
        "plan_pin_assets" => rootfs_pins::op_plan_pin_assets(payload),
        "resolve_apt_updates" => rootfs_pins::op_resolve_apt_updates(payload),
        "rootfs_components" => rootfs_pins::op_rootfs_components(payload),
        "assemble_runtime_index" => rootfs_pins::op_assemble_runtime_index(payload),
        _ => Err(RpcError::value_error(format!("unknown android op: {op}"))),
    }
}

pub(crate) fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error(format!("{key} must be a string")))
}

pub(crate) fn req_bool(payload: &Value, key: &str) -> RpcResult<bool> {
    payload
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::type_error(format!("{key} must be a bool")))
}

/// Recursively sort all JSON object keys lexicographically (matching Python `sort_keys=True`).
pub(crate) fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), sort_json_value(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Compact, key-sorted UTF-8 JSON matching `json.dumps(v, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
pub(crate) fn canonical_json_string(value: &Value) -> RpcResult<String> {
    let sorted = sort_json_value(value);
    serde_json::to_string(&sorted)
        .map_err(|e| RpcError::value_error(format!("canonical JSON serialization failed: {e}")))
}

fn escape_non_ascii_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut utf16 = [0u16; 2];
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut utf16) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Pretty 2-space-indented, key-sorted JSON matching `json.dumps(v, indent=2, sort_keys=True, ensure_ascii=...)`.
pub(crate) fn pretty_json_string(value: &Value, ensure_ascii: bool) -> RpcResult<String> {
    let sorted = sort_json_value(value);
    let raw = serde_json::to_string_pretty(&sorted)
        .map_err(|e| RpcError::value_error(format!("pretty JSON serialization failed: {e}")))?;
    if ensure_ascii {
        Ok(escape_non_ascii_json(&raw))
    } else {
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_and_pretty_json_sort_keys_recursively() {
        let input = json!({"b": 1, "a": {"z": [], "m": "café"}});
        assert_eq!(
            canonical_json_string(&input).unwrap(),
            r#"{"a":{"m":"café","z":[]},"b":1}"#
        );
        assert_eq!(
            pretty_json_string(&input, true).unwrap(),
            "{\n  \"a\": {\n    \"m\": \"caf\\u00e9\",\n    \"z\": []\n  },\n  \"b\": 1\n}"
        );
        assert_eq!(
            pretty_json_string(&input, false).unwrap(),
            "{\n  \"a\": {\n    \"m\": \"café\",\n    \"z\": []\n  },\n  \"b\": 1\n}"
        );
    }

    #[test]
    fn every_registered_op_is_dispatched() {
        for &full_op in OPS {
            let sub = full_op.strip_prefix("android.").expect("android. prefix");
            if let Err(err) = dispatch(sub, &json!({})) {
                assert!(
                    !err.message.starts_with("unknown android op:"),
                    "op {full_op} not wired in dispatch"
                );
            }
        }
    }
}
