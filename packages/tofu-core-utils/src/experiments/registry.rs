//! Provider identity validation, registry conflict/version resolution, digests, and catalog building.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::json_store::open_regular_nofollow;

use super::contracts::{is_valid_digest, is_valid_identifier, is_valid_version};

pub(crate) fn plugin_error(msg: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("ExperimentPluginError", msg)
}

/// Fingerprint one provider source file via SHA-256 hex digest.
pub fn implementation_digest(payload: &Value) -> CoreUtilsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("path must be a string"))?;
    let map_io = |err: std::io::Error| match err.kind() {
        ErrorKind::NotFound => CoreUtilsError::file_not_found(format!("{path}: {err}")),
        ErrorKind::PermissionDenied => CoreUtilsError::permission_error(format!("{path}: {err}")),
        ErrorKind::IsADirectory => CoreUtilsError::is_a_directory(format!("{path}: {err}")),
        _ => CoreUtilsError::os_error(format!("{path}: {err}")),
    };
    let mut file = open_regular_nofollow(Path::new(path)).map_err(map_io)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(map_io)?;
    Ok(Value::String(hex::encode(hasher.finalize())))
}

fn check_provider_identity_fields(
    plugin_id: &str,
    capability_id: &str,
    version: &str,
    digest: &str,
) -> CoreUtilsResult<()> {
    if !is_valid_identifier(plugin_id) {
        return Err(plugin_error("invalid experiment plugin_id"));
    }
    if !is_valid_identifier(capability_id) {
        return Err(plugin_error("invalid experiment capability id"));
    }
    if !is_valid_version(version) {
        return Err(plugin_error("invalid experiment plugin version"));
    }
    if !is_valid_digest(digest) {
        return Err(plugin_error("implementation_digest must be SHA-256"));
    }
    Ok(())
}

/// Validate `StrategyProvider`, `MetricProvider`, `AnalyzerProvider`, or `ExperimentPlugin`.
pub fn validate_provider(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(plugin_error(
            "provider validation payload must be an object",
        ));
    };
    let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "strategy" => {
            let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
            let capability_id = map
                .get("capability_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = map.get("version").and_then(Value::as_str).unwrap_or("");
            let digest = map.get("digest").and_then(Value::as_str).unwrap_or("");
            check_provider_identity_fields(plugin_id, capability_id, version, digest)?;
            let callbacks_ok = map
                .get("callbacks_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !callbacks_ok {
                return Err(plugin_error("strategy callbacks must be callable"));
            }
            Ok(Value::Bool(true))
        }
        "metric" => {
            let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
            let capability_id = map
                .get("capability_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = map.get("version").and_then(Value::as_str).unwrap_or("");
            let digest = map.get("digest").and_then(Value::as_str).unwrap_or("");
            check_provider_identity_fields(plugin_id, capability_id, version, digest)?;
            let direction = map.get("direction").and_then(Value::as_str).unwrap_or("");
            if !matches!(direction, "increase" | "decrease" | "guardrail") {
                return Err(plugin_error("metric direction is unsupported"));
            }
            let unit = map.get("unit").and_then(Value::as_str).unwrap_or("");
            let extract_ok = map
                .get("extract_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unit.is_empty() || !extract_ok {
                return Err(plugin_error("metric unit and extractor are required"));
            }
            Ok(Value::Bool(true))
        }
        "analyzer" => {
            let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
            let capability_id = map
                .get("capability_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = map.get("version").and_then(Value::as_str).unwrap_or("");
            let digest = map.get("digest").and_then(Value::as_str).unwrap_or("");
            check_provider_identity_fields(plugin_id, capability_id, version, digest)?;
            let analyze_ok = map
                .get("analyze_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !analyze_ok {
                return Err(plugin_error("analyzer callback must be callable"));
            }
            Ok(Value::Bool(true))
        }
        "plugin" => {
            let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
            let version = map.get("version").and_then(Value::as_str).unwrap_or("");
            if !is_valid_identifier(plugin_id) {
                return Err(plugin_error("invalid experiment plugin id"));
            }
            if !is_valid_version(version) {
                return Err(plugin_error("invalid experiment plugin version"));
            }
            let Some(Value::Array(providers)) = map.get("providers") else {
                return Err(plugin_error("experiment plugin contributes no capability"));
            };
            if providers.is_empty() {
                return Err(plugin_error("experiment plugin contributes no capability"));
            }
            for provider in providers {
                let p_id = provider
                    .get("plugin_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let p_ver = provider
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if p_id != plugin_id || p_ver != version {
                    return Err(plugin_error(
                        "bundle and provider plugin identity must match",
                    ));
                }
            }
            Ok(Value::Bool(true))
        }
        _ => Err(plugin_error(format!("unknown provider kind: {kind}"))),
    }
}

fn parse_triple_keys(val: Option<&Value>) -> Vec<(String, String, String)> {
    let Some(Value::Array(items)) = val else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|entry| {
            let arr = entry.as_array()?;
            if arr.len() != 3 {
                return None;
            }
            Some((
                arr[0].as_str()?.to_owned(),
                arr[1].as_str()?.to_owned(),
                arr[2].as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn parse_pair_keys(val: Option<&Value>) -> HashSet<(String, String)> {
    let Some(Value::Array(items)) = val else {
        return HashSet::new();
    };
    items
        .iter()
        .filter_map(|entry| {
            let arr = entry.as_array()?;
            if arr.len() != 2 {
                return None;
            }
            Some((arr[0].as_str()?.to_owned(), arr[1].as_str()?.to_owned()))
        })
        .collect()
}

fn has_duplicates(keys: &[(String, String, String)]) -> bool {
    let mut seen: HashSet<&(String, String, String)> = HashSet::with_capacity(keys.len());
    keys.iter().any(|k| !seen.insert(k))
}

/// Validate atomic plugin registration against existing registry keys.
pub fn registry_check_register(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(plugin_error("register payload must be an object"));
    };
    let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
    let version = map.get("version").and_then(Value::as_str).unwrap_or("");

    let strategy_keys = parse_triple_keys(map.get("strategy_keys"));
    let metric_keys = parse_triple_keys(map.get("metric_keys"));
    let analyzer_keys = parse_triple_keys(map.get("analyzer_keys"));

    if has_duplicates(&strategy_keys)
        || has_duplicates(&metric_keys)
        || has_duplicates(&analyzer_keys)
    {
        return Err(plugin_error("plugin contains duplicate capability ids"));
    }

    let existing_plugins = parse_pair_keys(map.get("existing_plugins"));
    if existing_plugins.contains(&(plugin_id.to_owned(), version.to_owned())) {
        return Err(plugin_error(format!(
            "experiment plugin version already registered: {plugin_id}@{version}"
        )));
    }

    let existing_strategies: HashSet<(String, String, String)> =
        parse_triple_keys(map.get("existing_strategies"))
            .into_iter()
            .collect();
    let existing_metrics: HashSet<(String, String, String)> =
        parse_triple_keys(map.get("existing_metrics"))
            .into_iter()
            .collect();
    let existing_analyzers: HashSet<(String, String, String)> =
        parse_triple_keys(map.get("existing_analyzers"))
            .into_iter()
            .collect();

    for key in &strategy_keys {
        if existing_strategies.contains(key) {
            return Err(plugin_error(format!(
                "experiment capability already registered: ('{}', '{}', '{}')",
                key.0, key.1, key.2
            )));
        }
    }
    for key in &metric_keys {
        if existing_metrics.contains(key) {
            return Err(plugin_error(format!(
                "experiment capability already registered: ('{}', '{}', '{}')",
                key.0, key.1, key.2
            )));
        }
    }
    for key in &analyzer_keys {
        if existing_analyzers.contains(key) {
            return Err(plugin_error(format!(
                "experiment capability already registered: ('{}', '{}', '{}')",
                key.0, key.1, key.2
            )));
        }
    }

    Ok(Value::Bool(true))
}

/// Validate an optional version parameter for provider lookup.
pub fn registry_validate_version(payload: &Value) -> CoreUtilsResult<Value> {
    match payload.get("version") {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(v)) if is_valid_version(v) => Ok(Value::String(v.clone())),
        _ => Err(plugin_error("experiment plugin version is invalid")),
    }
}

/// Resolve an exact or unambiguous provider version, failing loud on missing/ambiguous versions.
pub fn registry_select_version(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(plugin_error("lookup payload must be an object"));
    };
    let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
    let plugin_id = map.get("plugin_id").and_then(Value::as_str).unwrap_or("");
    let capability_id = map
        .get("capability_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let requested_version = match map.get("version") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if is_valid_version(v) => Some(v.as_str()),
        _ => return Err(plugin_error("experiment plugin version is invalid")),
    };

    let available: Vec<String> = map
        .get("available_versions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut matches: Vec<String> = match requested_version {
        Some(req) => available.into_iter().filter(|v| v == req).collect(),
        None => available,
    };

    let reference = format!("{plugin_id}/{capability_id}");
    if matches.is_empty() {
        let suffix = requested_version.map_or(String::new(), |v| format!("@{v}"));
        return Err(plugin_error(format!(
            "required experiment {kind} is unavailable: {reference}{suffix}"
        )));
    }
    if matches.len() > 1 {
        matches.sort();
        return Err(plugin_error(format!(
            "experiment {kind} version is ambiguous for {reference}; choose pluginVersion from: {}",
            matches.join(", ")
        )));
    }
    Ok(Value::String(matches.swap_remove(0)))
}

/// Build the sorted callback-free `tofu.experiment-plugin-catalog/v1` document.
pub fn registry_catalog(payload: &Value) -> CoreUtilsResult<Value> {
    let mut plugins: Vec<Value> = payload
        .get("plugins")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    plugins.sort_by(|a, b| {
        let key_a = (
            a.get("pluginId").and_then(Value::as_str).unwrap_or(""),
            a.get("version").and_then(Value::as_str).unwrap_or(""),
        );
        let key_b = (
            b.get("pluginId").and_then(Value::as_str).unwrap_or(""),
            b.get("version").and_then(Value::as_str).unwrap_or(""),
        );
        key_a.cmp(&key_b)
    });
    Ok(json!({
        "contractVersion": "tofu.experiment-plugin-catalog/v1",
        "plugins": plugins,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implementation_digest_streams_regular_file_and_rejects_non_regular() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("provider.bin");
        let data = vec![0x5au8; 200 * 1024];
        std::fs::write(&file, &data).unwrap();
        let expected = hex::encode(Sha256::digest(&data));
        let got = implementation_digest(&json!({"path": file.to_str().unwrap()})).unwrap();
        assert_eq!(got, Value::String(expected));

        let missing_err =
            implementation_digest(&json!({"path": dir.path().join("absent").to_str().unwrap()}))
                .unwrap_err();
        assert_eq!(missing_err.error_type, "FileNotFoundError");

        let dir_err =
            implementation_digest(&json!({"path": dir.path().to_str().unwrap()})).unwrap_err();
        assert_eq!(dir_err.error_type, "IsADirectoryError");

        #[cfg(unix)]
        {
            let link = dir.path().join("link.bin");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            let link_err =
                implementation_digest(&json!({"path": link.to_str().unwrap()})).unwrap_err();
            assert_ne!(link_err.error_type, "FileNotFoundError");

            let fifo = dir.path().join("pipe.bin");
            crate::json_store::test_make_fifo(&fifo);
            let fifo_str = fifo.to_str().unwrap().to_owned();
            let fifo_err = crate::json_store::test_run_nonblocking(
                &fifo,
                "implementation_digest",
                move || implementation_digest(&json!({"path": fifo_str})).unwrap_err(),
            );
            assert_ne!(fifo_err.error_type, "FileNotFoundError");
        }
    }
}
