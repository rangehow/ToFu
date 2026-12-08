//! Owner-scoped file operations for mounted cloud drives and storage resources
//! registered in the Unified Resource Hub (`resource_hub.items.v1`).
//!
//! Security invariants:
//! - Strictly scoped to the authenticated owner (`ctx.verify_owner()`).
//! - Reads only enabled items in `resource_hub.items.v1` belonging to the owner.
//! - Never reads or exposes `secret_sealed`.
//! - Confines every path strictly inside the canonicalized `mount_path` and refuses
//!   any overlap with Tofu's own `config` directory.
//! - Enforces `access_mode` (`read_only` refuses writes; `read_write` allows atomic writes).

use super::super::fs_ops::{atomic_write_file, looks_binary, resolve_confined_path};
use super::super::storage_tools::{storage_err_run, StorageToolContext};
use crate::engine::types::ToolRun;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use tofu_resource_fabric::hub::{CustomResourceRecord, HubAccessMode, HUB_ITEMS_NAMESPACE};

pub const NAME: &str = "resource_storage";
const DEFAULT_MAX_BYTES: usize = 65_536;
const MAX_READ_BYTES: usize = 262_144;
const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_ENTRIES: usize = 100;
const MAX_ENTRIES: usize = 500;

pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource_id": {
                "type": "string",
                "description": "ID or exact display name of an enabled mounted cloud drive or storage resource from the Resource Hub / resource_query."
            },
            "action": {
                "type": "string",
                "enum": ["list", "read", "write", "stat"],
                "description": "Operation to perform on the mounted storage resource."
            },
            "path": {
                "type": "string",
                "description": "Relative path inside the mounted storage root. Defaults to '.' for list."
            },
            "content": {
                "type": "string",
                "description": "UTF-8 file contents to write when action is 'write'."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_READ_BYTES,
                "description": "Maximum bytes to read when action is 'read' (default 65536)."
            },
            "max_entries": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_ENTRIES,
                "description": "Maximum directory entries to return when action is 'list' (default 100)."
            }
        },
        "required": ["resource_id", "action"],
        "additionalProperties": false
    })
}

pub fn specification() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": NAME,
            "description": "List, inspect, read, or write files inside a mounted cloud drive (Google Drive, OneDrive, Rclone, WebDAV, S3, NAS) or storage resource registered in the user's Resource Hub. Pass resource_id (ID or exact name from resource_query or the Available User Resources context) and a relative path.",
            "parameters": schema()
        }
    })
}

fn expand_mount_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if trimmed == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

fn find_owner_item(
    ctx: &StorageToolContext<'_>,
    selector: &str,
) -> Result<Option<CustomResourceRecord>, ToolRun> {
    let prefix = format!("{}:", ctx.owner_user_id);
    let request = json!({
        "namespace": HUB_ITEMS_NAMESPACE,
        "prefix": prefix,
        "after_key": "",
        "limit": 500,
    });
    let rows = match ctx
        .client
        .query("record.list", request.as_object(), None, None)
    {
        Ok(val) => val,
        Err(error) => return Err(storage_err_run(NAME, error)),
    };
    let Some(arr) = rows.as_array() else {
        return Ok(None);
    };
    let needle = selector.trim();
    let mut name_match: Option<CustomResourceRecord> = None;
    for row in arr {
        let Ok(item) = serde_json::from_value::<CustomResourceRecord>(row["value"].clone()) else {
            continue;
        };
        if !item.enabled {
            continue;
        }
        if item.id == needle || format!("custom:{}", item.id) == needle {
            return Ok(Some(item));
        }
        if name_match.is_none() && item.name.eq_ignore_ascii_case(needle) {
            name_match = Some(item);
        }
    }
    Ok(name_match)
}

pub(in crate::engine::tools) fn execute(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    config_dir: Option<&Path>,
) -> ToolRun {
    if let Err(error) = ctx.verify_owner() {
        return error;
    }
    let Some(selector) = args["resource_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "resource_storage requires resource_id.".into(),
            is_error: true,
        };
    };
    let Some(action) = args["action"].as_str() else {
        return ToolRun::Finished {
            output: "resource_storage requires action ('list', 'read', 'write', or 'stat').".into(),
            is_error: true,
        };
    };

    let item = match find_owner_item(ctx, selector) {
        Ok(Some(item)) => item,
        Ok(None) => {
            return ToolRun::Finished {
                output: format!(
                    "No enabled Resource Hub storage item matching '{selector}' was found. Call resource_query to inspect available resources."
                ),
                is_error: true,
            }
        }
        Err(err) => return err,
    };

    let Some(raw_mount) = item
        .mount_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: format!(
                "Resource '{}' has no local mount_path configured (endpoint: {}). Mount it or use its endpoint directly.",
                item.name,
                item.endpoint.as_deref().unwrap_or("none")
            ),
            is_error: true,
        };
    };

    let mount_path = expand_mount_path(raw_mount);
    let canonical_root = match fs::canonicalize(&mount_path) {
        Ok(path) if path.is_dir() => path,
        Ok(_) => {
            return ToolRun::Finished {
                output: format!(
                    "Mounted resource '{}' path '{}' is not a directory.",
                    item.name, raw_mount
                ),
                is_error: true,
            }
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!(
                    "Mounted resource '{}' is unavailable at '{}': {err}",
                    item.name, raw_mount
                ),
                is_error: true,
            }
        }
    };

    if let Some(cfg) = config_dir.and_then(|p| fs::canonicalize(p).ok()) {
        if canonical_root.starts_with(&cfg) || cfg.starts_with(&canonical_root) {
            return ToolRun::RefusedBeforeEntry {
                reason:
                    "Mounted storage resources cannot access Tofu server configuration directories."
                        .into(),
            };
        }
    }

    let raw_rel = args["path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let target = match resolve_confined_path(&canonical_root, raw_rel) {
        Ok(path) => path,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Invalid path '{raw_rel}' inside '{}': {err}", item.name),
                is_error: true,
            }
        }
    };

    match action {
        "list" => {
            if !target.is_dir() {
                return ToolRun::Finished {
                    output: format!("'{}' in '{}' is not a directory.", raw_rel, item.name),
                    is_error: true,
                };
            }
            let max_entries = args["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_MAX_ENTRIES)
                .clamp(1, MAX_ENTRIES);
            let read_dir = match fs::read_dir(&target) {
                Ok(rd) => rd,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Failed to list '{}' in '{}': {err}", raw_rel, item.name),
                        is_error: true,
                    }
                }
            };
            let mut entries = Vec::new();
            let mut truncated = false;
            for entry in read_dir.flatten() {
                if entries.len() >= max_entries {
                    truncated = true;
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = entry.metadata().ok();
                let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                entries.push(json!({
                    "name": name,
                    "kind": if is_dir { "dir" } else { "file" },
                    "size_bytes": size,
                }));
            }
            entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "mount_path": raw_mount,
                    "access_mode": item.access_mode,
                    "path": raw_rel,
                    "entries": entries,
                    "truncated": truncated,
                })
                .to_string(),
                is_error: false,
            }
        }
        "stat" => match fs::metadata(&target) {
            Ok(meta) => ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "path": raw_rel,
                    "exists": true,
                    "kind": if meta.is_dir() { "dir" } else { "file" },
                    "size_bytes": meta.len(),
                    "access_mode": item.access_mode,
                })
                .to_string(),
                is_error: false,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "path": raw_rel,
                    "exists": false,
                })
                .to_string(),
                is_error: false,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Failed to stat '{raw_rel}' in '{}': {err}", item.name),
                is_error: true,
            },
        },
        "read" => {
            if !target.is_file() {
                return ToolRun::Finished {
                    output: format!("'{raw_rel}' in '{}' is not a readable file.", item.name),
                    is_error: true,
                };
            }
            let max_bytes = args["max_bytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_MAX_BYTES)
                .clamp(1, MAX_READ_BYTES);
            let bytes = match fs::read(&target) {
                Ok(b) => b,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Failed to read '{raw_rel}' in '{}': {err}", item.name),
                        is_error: true,
                    }
                }
            };
            let total_bytes = bytes.len();
            let truncated = total_bytes > max_bytes;
            let slice = &bytes[..total_bytes.min(max_bytes)];
            if looks_binary(slice) {
                return ToolRun::Finished {
                    output: json!({
                        "resource_id": item.id,
                        "resource_name": item.name,
                        "path": raw_rel,
                        "binary": true,
                        "size_bytes": total_bytes,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            let text = String::from_utf8_lossy(slice).into_owned();
            ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "path": raw_rel,
                    "size_bytes": total_bytes,
                    "truncated": truncated,
                    "content": text,
                })
                .to_string(),
                is_error: false,
            }
        }
        "write" => {
            if item.access_mode == Some(HubAccessMode::ReadOnly) {
                return ToolRun::RefusedBeforeEntry {
                    reason: format!(
                        "Resource '{}' is configured as read_only. Switch it to read_write in the Resource Hub to allow writes.",
                        item.name
                    ),
                };
            }
            if raw_rel == "." {
                return ToolRun::Finished {
                    output: "Specify a file path inside the mounted resource to write.".into(),
                    is_error: true,
                };
            }
            let Some(content) = args["content"].as_str() else {
                return ToolRun::Finished {
                    output: "resource_storage write requires string 'content'.".into(),
                    is_error: true,
                };
            };
            if content.len() > MAX_WRITE_BYTES {
                return ToolRun::Finished {
                    output: format!(
                        "Content exceeds {MAX_WRITE_BYTES}-byte limit for resource_storage write."
                    ),
                    is_error: true,
                };
            }
            if let Some(parent) = target.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    return ToolRun::Finished {
                        output: format!(
                            "Failed to create parent directory in '{}': {err}",
                            item.name
                        ),
                        is_error: true,
                    };
                }
            }
            if let Err(err) = atomic_write_file(&target, content.as_bytes()) {
                return ToolRun::Finished {
                    output: format!("Failed to write '{raw_rel}' in '{}': {err}", item.name),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "path": raw_rel,
                    "bytes_written": content.len(),
                    "ok": true,
                })
                .to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Unknown resource_storage action '{other}'."),
            is_error: true,
        },
    }
}
