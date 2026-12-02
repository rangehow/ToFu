//! Pure-Rust desktop installer mirror planning and integrity verification (`lib/desktop_dist/mirror.py`).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::desktop_dist::platforms::fnmatch_match;
use crate::desktop_dist::store::{
    is_regular_non_symlink, is_safe_artifact_filename, load_manifest_obj, now_unix_f64,
    safe_artifact_path, valid_artifacts_map,
};
use crate::error::{OpsError, OpsResult};

pub fn file_sha256(path: &Path) -> OpsResult<String> {
    let mut fh = File::open(path)
        .map_err(|e| OpsError::os_error(format!("failed to open {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = fh
            .read(&mut buf)
            .map_err(|e| OpsError::os_error(format!("failed to read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn parse_release_sha256(asset: &Value) -> OpsResult<String> {
    let Some(digest) = asset.get("digest") else {
        return Ok(String::new());
    };
    if digest.is_null() {
        return Ok(String::new());
    }
    let Some(s) = digest.as_str() else {
        return Err(OpsError::value_error("invalid release SHA-256 digest"));
    };
    let Some(hex_part) = s.strip_prefix("sha256:") else {
        return Err(OpsError::value_error("invalid release SHA-256 digest"));
    };
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OpsError::value_error("invalid release SHA-256 digest"));
    }
    Ok(hex_part.to_ascii_lowercase())
}

fn parse_expected_size(asset: &Value) -> OpsResult<Option<u64>> {
    let Some(val) = asset.get("size") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    // Match Python `type(expected_size) is not int or expected_size <= 0`.
    let Some(n) = val.as_i64() else {
        return Err(OpsError::value_error("invalid release asset size"));
    };
    if n <= 0 {
        return Err(OpsError::value_error("invalid release asset size"));
    }
    Ok(Some(n as u64))
}

fn is_falsy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !b,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
    }
}

pub fn op_stale(payload: &Value) -> OpsResult<Value> {
    let max_age_s = payload
        .get("max_age_s")
        .and_then(Value::as_f64)
        .unwrap_or(21600.0);
    let error_retry_s = payload
        .get("error_retry_s")
        .and_then(Value::as_f64)
        .unwrap_or(60.0);
    let behind_server = payload
        .get("behind_server")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (manifest_age, last_error_age, last_check_age) =
        if let Some(store_dir) = payload.get("store_dir").and_then(Value::as_str) {
            let m = load_manifest_obj(store_dir);
            let now = now_unix_f64();
            let refreshed = m.get("refreshed_at").and_then(Value::as_f64).unwrap_or(0.0);
            let checked = m.get("checked_at").and_then(Value::as_f64).unwrap_or(0.0);
            let err_at = m
                .get("last_error")
                .and_then(Value::as_object)
                .and_then(|e| e.get("at"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let newest = refreshed.max(checked);
            (
                if refreshed == 0.0 {
                    None
                } else {
                    Some((now - refreshed).max(0.0))
                },
                if err_at == 0.0 {
                    None
                } else {
                    Some((now - err_at).max(0.0))
                },
                if newest == 0.0 {
                    None
                } else {
                    Some((now - newest).max(0.0))
                },
            )
        } else {
            (
                payload.get("manifest_age_s").and_then(Value::as_f64),
                payload.get("last_error_age_s").and_then(Value::as_f64),
                payload.get("last_check_age_s").and_then(Value::as_f64),
            )
        };

    let Some(age) = manifest_age else {
        return Ok(Value::Bool(true));
    };
    if age > max_age_s {
        return Ok(Value::Bool(true));
    }
    if let Some(err_age) = last_error_age {
        return Ok(Value::Bool(err_age > error_retry_s));
    }
    let stale = behind_server && last_check_age.is_some_and(|c| c > error_retry_s);
    Ok(Value::Bool(stale))
}

pub fn op_file_sha256(payload: &Value) -> OpsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing path"))?;
    Ok(Value::String(file_sha256(Path::new(path))?))
}

pub fn op_release_sha256(payload: &Value) -> OpsResult<Value> {
    let asset = payload.get("asset").unwrap_or(&Value::Null);
    Ok(Value::String(parse_release_sha256(asset)?))
}

pub fn op_plan_refresh(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let loaded_manifest;
    let manifest_ref: Option<&Value> = match payload.get("manifest") {
        Some(m) if !m.is_null() => Some(m),
        _ => {
            loaded_manifest = Value::Object(load_manifest_obj(store_dir));
            Some(&loaded_manifest)
        }
    };
    let synced_age = payload
        .get("synced_age")
        .and_then(Value::as_f64)
        .or_else(|| {
            let ts = manifest_ref
                .and_then(|m| m.get("refreshed_at"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if ts == 0.0 {
                None
            } else {
                Some((now_unix_f64() - ts).max(0.0))
            }
        });
    let max_age_s = payload
        .get("max_age_s")
        .and_then(Value::as_f64)
        .unwrap_or(21600.0);
    let platform_rows = payload
        .get("platform_rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefer_rows = payload
        .get("prefer_rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // 1. Same-tag fast path
    let manifest_tag = manifest_ref
        .and_then(|m| m.get("tag"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let last_err = manifest_ref.and_then(|m| m.get("last_error"));
    if !tag.is_empty()
        && tag == manifest_tag
        && is_falsy(last_err)
        && synced_age.is_some_and(|a| a <= max_age_s)
    {
        return Ok(json!({"action": "checked"}));
    }

    // 2. Wanted-asset selection
    let mut wanted: IndexMap<String, (&Value, &Value)> = IndexMap::new();
    for row in platform_rows {
        let Some(arr) = row.as_array() else {
            continue;
        };
        let Some(pattern) = arr.get(3).and_then(Value::as_str) else {
            continue;
        };
        let hit = assets.iter().find(|a| {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            is_safe_artifact_filename(name) && fnmatch_match(name, pattern)
        });
        if let Some(asset) = hit {
            if let Some(name) = asset.get("name").and_then(Value::as_str) {
                wanted.insert(name.to_owned(), (row, asset));
            }
        }
    }
    if wanted.is_empty() {
        return Ok(json!({"action": "no_matching_assets"}));
    }

    // 3. Priority ordering
    let mut order: Vec<(String, &Value, &Value)> =
        wanted.into_iter().map(|(k, (r, a))| (k, r, a)).collect();
    if !prefer_rows.is_empty() {
        order.sort_by_key(|(_, row, _)| !prefer_rows.iter().any(|p| p == *row));
    }

    let wanted_names: Vec<Value> = order.iter().map(|(n, _, _)| json!(n)).collect();
    let existing = valid_artifacts_map(store_dir);

    let mut items = Vec::with_capacity(order.len());
    for (name, row, asset) in order {
        let arr = row.as_array();
        let os_key = arr
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("");
        let arch = arr
            .and_then(|a| a.get(1))
            .and_then(Value::as_str)
            .unwrap_or("");
        let label = arr
            .and_then(|a| a.get(2))
            .and_then(Value::as_str)
            .unwrap_or("");
        let url = asset.get("url").and_then(Value::as_str).unwrap_or("");

        let Some(dest_pb) = safe_artifact_path(store_dir, &name) else {
            items.push(json!({
                "action": "unsafe",
                "name": name,
            }));
            continue;
        };
        let dest_str = dest_pb.to_string_lossy().into_owned();
        let cur = existing.get(&name);

        if cur.and_then(|c| c.get("source")).and_then(Value::as_str) == Some("built")
            && dest_pb.is_file()
        {
            items.push(json!({
                "action": "skip_built",
                "name": name,
                "dest": dest_str,
            }));
            continue;
        }

        let expected_sha = match parse_release_sha256(asset) {
            Ok(s) => s,
            Err(e) => {
                items.push(json!({
                    "action": "error",
                    "name": name,
                    "dest": dest_str,
                    "error": e.message,
                }));
                continue;
            }
        };
        let expected_size = match parse_expected_size(asset) {
            Ok(sz) => sz,
            Err(e) => {
                items.push(json!({
                    "action": "error",
                    "name": name,
                    "dest": dest_str,
                    "error": e.message,
                }));
                continue;
            }
        };

        let local_matches_size = cur.is_some()
            && dest_pb.is_file()
            && expected_size.is_some_and(|exp| {
                cur.and_then(|c| c.get("size")).and_then(Value::as_u64) == Some(exp)
                    && fs::metadata(&dest_pb).map(|m| m.len()).ok() == Some(exp)
            });

        let action = if local_matches_size {
            if expected_sha.is_empty() {
                "skip_unchanged"
            } else if cur.and_then(|c| c.get("sha256")).and_then(Value::as_str)
                == Some(expected_sha.as_str())
            {
                "verify_local"
            } else {
                "download"
            }
        } else {
            "download"
        };

        items.push(json!({
            "action": action,
            "name": name,
            "os": os_key,
            "arch": arch,
            "label": label,
            "url": url,
            "dest": dest_str,
            "expected_sha": expected_sha,
            "expected_size": expected_size,
            "cur": cur.cloned().unwrap_or(Value::Null),
        }));
    }

    Ok(json!({
        "action": "sync",
        "wanted_names": wanted_names,
        "items": items,
    }))
}

pub fn op_finalize_download(payload: &Value) -> OpsResult<Value> {
    let part_path = payload
        .get("part_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing part_path"))?;
    let dest_path = payload
        .get("dest_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dest_path"))?;
    let size = payload
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| OpsError::value_error("missing size"))?;
    let sha = payload
        .get("sha")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing sha"))?;
    let expected_size = payload.get("expected_size").and_then(Value::as_u64);
    let expected_sha = payload
        .get("expected_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let os_key = payload.get("os").and_then(Value::as_str).unwrap_or("");
    let arch = payload.get("arch").and_then(Value::as_str).unwrap_or("");
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
    let digest_source = payload
        .get("release_digest_source")
        .and_then(Value::as_str)
        .unwrap_or("release-sha256sums");

    if let Some(exp) = expected_size {
        if size != exp {
            let _ = fs::remove_file(part_path);
            return Err(OpsError::value_error(
                "download size differs from release metadata",
            ));
        }
    }
    if !expected_sha.is_empty() && sha != expected_sha {
        let _ = fs::remove_file(part_path);
        return Err(OpsError::value_error(
            "download SHA-256 differs from release metadata",
        ));
    }

    fs::rename(part_path, dest_path)
        .map_err(|e| OpsError::os_error(format!("failed to replace {dest_path}: {e}")))?;

    let integrity_source = if !expected_sha.is_empty() {
        digest_source
    } else {
        "computed-only"
    };
    Ok(json!({
        "os": os_key,
        "arch": arch,
        "label": label,
        "filename": filename,
        "size": size,
        "sha256": sha,
        "source": "mirrored",
        "release_sha256": expected_sha,
        "integrity_source": integrity_source,
        "version": tag.trim_start_matches('v'),
        "kind": "full",
        "fetched_at": now_unix_f64(),
    }))
}

pub fn op_keep_set(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut keep: HashSet<String> = payload
        .get("wanted_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let loaded_arts;
    let arts = match payload.get("artifacts").and_then(Value::as_object) {
        Some(obj) => obj,
        None => {
            loaded_arts = valid_artifacts_map(store_dir);
            &loaded_arts
        }
    };

    let mut kept_stale = Vec::new();
    for (name, entry) in arts {
        if keep.contains(name) {
            continue;
        }
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("source").and_then(Value::as_str) != Some("mirrored") {
            continue;
        }
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("full");
        if kind != "full" {
            continue;
        }
        let os_key = obj.get("os").and_then(Value::as_str);
        let arch = obj.get("arch").and_then(Value::as_str);

        let served = arts.iter().any(|(n, e)| {
            if n == name {
                return false;
            }
            let Some(eo) = e.as_object() else {
                return false;
            };
            eo.get("os").and_then(Value::as_str) == os_key
                && eo.get("arch").and_then(Value::as_str) == arch
                && eo.get("kind").and_then(Value::as_str).unwrap_or("full") == kind
                && safe_artifact_path(store_dir, n).is_some_and(|p| is_regular_non_symlink(&p))
        });

        if !served {
            keep.insert(name.clone());
            kept_stale.push(Value::String(name.clone()));
        }
    }

    let keep_vec: Vec<Value> = keep.into_iter().map(Value::String).collect();
    Ok(json!({
        "keep": keep_vec,
        "kept_stale": kept_stale,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_digest_validation() {
        assert_eq!(parse_release_sha256(&json!({})).unwrap(), "");
        assert_eq!(parse_release_sha256(&json!({"digest": null})).unwrap(), "");
        let good = format!("sha256:{}", "AB".repeat(32));
        assert_eq!(
            parse_release_sha256(&json!({"digest": good})).unwrap(),
            "ab".repeat(32)
        );
        for bad in [
            json!("sha256:bad"),
            json!(""),
            json!(12),
            json!(format!("md5:{}", "a".repeat(32))),
        ] {
            assert!(parse_release_sha256(&json!({"digest": bad})).is_err());
        }
    }

    #[test]
    fn stale_rules_match_contract() {
        assert_eq!(
            op_stale(&json!({"manifest_age_s": null})).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            op_stale(&json!({"manifest_age_s": 10.0, "max_age_s": 100.0, "behind_server": false}))
                .unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            op_stale(&json!({
                "manifest_age_s": 10.0,
                "max_age_s": 100.0,
                "behind_server": true,
                "last_check_age_s": 70.0,
                "error_retry_s": 60.0
            }))
            .unwrap(),
            Value::Bool(true)
        );
    }
}
