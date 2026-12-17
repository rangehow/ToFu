//! Owner-scoped file operations for mounted cloud drives and storage resources
//! registered in the Unified Resource Hub (`resource_hub.items.v1`).
//!
//! Security invariants:
//! - Strictly scoped to the authenticated owner (`ctx.verify_owner()`).
//! - Reads only enabled items in `resource_hub.items.v1` belonging to the owner.
//! - Never reads or exposes `secret_sealed`.
//! - Confines every path strictly inside the canonicalized `mount_path`, refuses
//!   any overlap with Tofu's protected server directories (`config`, `data`,
//!   `logs`, `uploads`), and enforces `TOFU_TENANT_MOUNTS_ROOT` default-deny
//!   confinement whenever a non-empty `tenant_id` is active.
//! - Enforces `access_mode` (`read_only` refuses writes; `read_write` allows atomic writes).

use super::super::fs_ops::{atomic_write_file, looks_binary, resolve_confined_path};
use super::super::storage_tools::{storage_err_run, StorageToolContext};
use super::super::McpHostClient;
use crate::engine::{
    cancel::CancelToken,
    provider_routing::{fernet_decrypt, fernet_encrypt, SecretKeySource},
    types::ToolRun,
};
use serde_json::{json, Value};
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_resource_fabric::{
    cloud_drive::CloudDriveDriver,
    gdrive::{
        Authorization as GdriveAuth, DriveAccessScope, GrantTokens as GdriveGrantTokens,
        OAuthClient as GdriveOAuthClient, Tokens as GdriveTokens,
        AUTHORIZATION_NAMESPACE as GDRIVE_AUTH_NAMESPACE, SECRET_PURPOSE as GDRIVE_SECRET_PURPOSE,
    },
    hub::{CustomResourceRecord, HubAccessMode, HUB_ITEMS_NAMESPACE, HUB_SECRET_PURPOSE},
    mount_confinement::{
        expand_tilde, resolve_allowed_mount_path, resolve_protected_dirs,
        validate_tenant_mount_scope, ResolvedMountPath,
    },
};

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
                "enum": ["list", "search", "read", "write", "stat", "mkdir"],
                "description": "Operation to perform on the cloud drive or storage resource."
            },
            "path": {
                "type": "string",
                "description": "Path inside the cloud drive or mounted storage root (e.g. '/', '/Papers/notes.md', or 'id:<file_id>'). Defaults to '/' for list."
            },
            "file_id": {
                "type": "string",
                "description": "Optional provider-specific file ID (from list/search) when reading files on Baidu Netdisk, Quark Drive, Aliyun Drive, or 123Pan."
            },
            "query": {
                "type": "string",
                "description": "Filename search query when action is 'search'."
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
            "description": "List, search, inspect, read, write, or create folders inside native cloud drives — including Baidu Netdisk (百度网盘), Quark Drive (夸克网盘), Aliyun Drive (阿里云盘), 123Pan, Nutstore (坚果云) / WebDAV, AList / OpenList, S3 / Aliyun OSS / Tencent COS / R2 / MinIO, OneDrive, Dropbox, Google Drive (resource_id='google_drive') — or any mounted storage/Obsidian/NAS directory registered in the user's Resource Hub.",
            "parameters": schema()
        }
    })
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

fn is_native_gdrive_selector(selector: &str) -> bool {
    matches!(
        selector.trim().to_ascii_lowercase().as_str(),
        "google_drive" | "gdrive" | "gdrive:managed" | "google drive"
    )
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn active_gdrive_token(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    cancel: &CancelToken,
) -> Result<(String, DriveAccessScope), &'static str> {
    let config = std::fs::read(config_dir.join("gdrive-oauth.json"))
        .map_err(|_| "Connect Google Drive in Resources first.")?;
    let client = GdriveOAuthClient::from_json(&config)?;
    let key = ctx.owner_user_id.to_string();
    let query =
        json!({"namespace": GDRIVE_AUTH_NAMESPACE, "key": key, "user_id": ctx.owner_user_id});
    let row = ctx
        .client
        .query("record.get", query.as_object(), None, None)
        .map_err(|_| "Could not read Google Drive authorization record.")?;
    if row.is_null() {
        return Err("Connect Google Drive in Resources first.");
    }
    let version = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or("Invalid Google Drive authorization version.")?;
    let mut auth: GdriveAuth = serde_json::from_value(row["value"].clone())
        .map_err(|_| "Invalid Google Drive authorization record.")?;
    let grant = auth
        .grant
        .as_mut()
        .filter(|g| g.client_id == client.client_id)
        .ok_or("Google Drive OAuth grant is missing or outdated; reconnect in Resources.")?;
    let scope = grant.access_scope;
    let secret_key = SecretKeySource::ConfigDir(config_dir.to_owned())
        .resolve_key_bytes()
        .map_err(|_| "Could not open Google Drive secret key.")?;
    let raw = fernet_decrypt(&secret_key, &grant.sealed_tokens)
        .ok_or("Could not decrypt Google Drive grant.")?;
    let mut envelope: Value =
        serde_json::from_slice(&raw).map_err(|_| "Invalid Google Drive grant envelope.")?;
    if envelope["purpose"] != GDRIVE_SECRET_PURPOSE
        || envelope["version"] != 1
        || envelope["owner_user_id"].as_u64() != Some(ctx.owner_user_id)
        || envelope["record_id"] != grant.id
    {
        return Err("Google Drive authorization binding mismatch.");
    }
    let mut tokens: GdriveGrantTokens =
        serde_json::from_str(envelope["value"].as_str().unwrap_or_default())
            .map_err(|_| "Invalid stored Google Drive tokens.")?;
    if tokens.expires_at > now_seconds().saturating_add(60) {
        return Ok((tokens.access, scope));
    }
    let form = client.refresh_form(&tokens.refresh);
    let refreshed = host
        .request(
            "native_gdrive_refresh",
            json!({"owner_user_id": ctx.owner_user_id, "form": form}),
            Some(cancel),
        )
        .map_err(|_| "Could not refresh Google Drive token; reconnect in Resources.")?;
    let incoming = GdriveTokens::from_google(refreshed, scope, false)?;
    tokens.access = incoming.access_token;
    if let Some(r) = incoming.refresh_token.filter(|s| !s.is_empty()) {
        tokens.refresh = r;
    }
    let now = now_seconds();
    tokens.expires_at = now.saturating_add(incoming.expires_in);
    envelope["value"] = json!(serde_json::to_string(&tokens).expect("tokens serialize"));
    let mut iv = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut iv))
        .map_err(|_| "Could not re-seal refreshed Google Drive tokens.")?;
    let re_sealed = fernet_encrypt(
        &secret_key,
        &serde_json::to_vec(&envelope).expect("envelope serialize"),
        iv,
        now as u64,
    )
    .ok_or("Could not re-seal refreshed Google Drive tokens.")?;
    grant.sealed_tokens = re_sealed;
    let put_args = json!({
        "namespace": GDRIVE_AUTH_NAMESPACE,
        "key": ctx.owner_user_id.to_string(),
        "user_id": ctx.owner_user_id,
        "expected_version": version,
        "value": auth,
    });
    let _ = ctx
        .client
        .command("record.put", put_args.as_object(), None, None);
    Ok((tokens.access, scope))
}

fn execute_native_gdrive(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    action: &str,
    config_dir: Option<&Path>,
    mcp_host: Option<&McpHostClient>,
    cancel: &CancelToken,
) -> ToolRun {
    let (Some(cfg), Some(host)) = (config_dir, mcp_host) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "Native Google Drive API requires a resident owner-scoped execution host."
                .into(),
        };
    };
    let (bearer, scope) = match active_gdrive_token(ctx, host, cfg, cancel) {
        Ok(pair) => pair,
        Err(reason) => {
            return ToolRun::Finished {
                output: reason.into(),
                is_error: true,
            }
        }
    };
    if action == "write" && scope == DriveAccessScope::ReadOnly {
        return ToolRun::RefusedBeforeEntry {
            reason: "Google Drive is connected with read_only scope. Reconnect with read_write access in Resources to write files.".into(),
        };
    }
    if action == "write" {
        if let Some(content) = args["content"].as_str() {
            if content.len() > MAX_WRITE_BYTES {
                return ToolRun::Finished {
                    output: format!(
                        "Content exceeds {MAX_WRITE_BYTES}-byte limit for resource_storage write."
                    ),
                    is_error: true,
                };
            }
        }
    }
    let mut request = json!({
        "owner_user_id": ctx.owner_user_id,
        "bearer": bearer,
        "action": action,
        "path": args["path"].as_str().unwrap_or("."),
    });
    if let Some(q) = args["query"].as_str() {
        request["query"] = json!(q);
    }
    if let Some(c) = args["content"].as_str() {
        request["content"] = json!(c);
    }
    if let Some(n) = args["max_bytes"].as_u64() {
        request["max_bytes"] = json!(n);
    }
    if let Some(n) = args["max_entries"].as_u64() {
        request["max_entries"] = json!(n);
    }
    match host.request("native_gdrive_op", request, Some(cancel)) {
        Ok(val) => ToolRun::Finished {
            output: val.to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Google Drive operation failed: {err}"),
            is_error: true,
        },
    }
}

fn open_hub_item_secret(
    ctx: &StorageToolContext<'_>,
    config_dir: &Path,
    item: &CustomResourceRecord,
) -> Result<Option<String>, &'static str> {
    let Some(sealed) = item.sealed_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let secret_key = SecretKeySource::ConfigDir(config_dir.to_owned())
        .resolve_key_bytes()
        .map_err(|_| "Could not open Resource Hub secret key.")?;
    let raw = fernet_decrypt(&secret_key, sealed)
        .ok_or("Could not decrypt Resource Hub item credential.")?;
    let envelope: Value =
        serde_json::from_slice(&raw).map_err(|_| "Invalid Resource Hub credential envelope.")?;
    if envelope["purpose"] != HUB_SECRET_PURPOSE
        || envelope["version"] != 1
        || envelope["owner_user_id"].as_u64() != Some(ctx.owner_user_id)
        || envelope["record_id"] != item.id
    {
        return Err("Resource Hub credential binding mismatch.");
    }
    Ok(envelope["value"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned))
}

fn execute_native_cloud_drive(
    ctx: &StorageToolContext<'_>,
    item: &CustomResourceRecord,
    driver: CloudDriveDriver,
    args: &Value,
    action: &str,
    config_dir: Option<&Path>,
    mcp_host: Option<&McpHostClient>,
    cancel: &CancelToken,
) -> ToolRun {
    let (Some(cfg), Some(host)) = (config_dir, mcp_host) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "Native cloud drive API requires a resident owner-scoped execution host."
                .into(),
        };
    };
    if matches!(action, "write" | "mkdir") && item.access_mode == Some(HubAccessMode::ReadOnly) {
        return ToolRun::RefusedBeforeEntry {
            reason: format!(
                "Cloud drive '{}' is configured as read_only. Switch it to read_write in the Resource Hub to allow writes.",
                item.name
            ),
        };
    }
    if action == "write" {
        if let Some(content) = args["content"].as_str() {
            if content.len() > MAX_WRITE_BYTES {
                return ToolRun::Finished {
                    output: format!(
                        "Content exceeds {MAX_WRITE_BYTES}-byte limit for resource_storage write."
                    ),
                    is_error: true,
                };
            }
        }
    }
    let secret = match open_hub_item_secret(ctx, cfg, item) {
        Ok(s) => s,
        Err(reason) => {
            return ToolRun::Finished {
                output: reason.into(),
                is_error: true,
            }
        }
    };
    let mut request = json!({
        "owner_user_id": ctx.owner_user_id,
        "driver": driver.as_str(),
        "resource_id": item.id,
        "resource_name": item.name,
        "endpoint": item.endpoint,
        "region": item.region,
        "cached_drive_id": item.last_probe.as_ref().and_then(|p| p.remote_drive_id.as_deref()),
        "action": action,
        "path": args["path"].as_str().unwrap_or("/"),
    });
    if let Some(sec) = secret {
        request["secret"] = json!(sec);
    }
    if let Some(fid) = args["file_id"].as_str().filter(|s| !s.is_empty()) {
        request["file_id"] = json!(fid);
    }
    if let Some(q) = args["query"].as_str() {
        request["query"] = json!(q);
    }
    if let Some(c) = args["content"].as_str() {
        request["content"] = json!(c);
    }
    if let Some(n) = args["max_bytes"].as_u64() {
        request["max_bytes"] = json!(n);
    }
    if let Some(n) = args["max_entries"].as_u64() {
        request["max_entries"] = json!(n);
    }
    match host.request("native_cloud_drive_op", request, Some(cancel)) {
        Ok(val) => ToolRun::Finished {
            output: val.to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Cloud drive '{}' operation failed: {err}", item.name),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn execute(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    config_dir: Option<&Path>,
    data_root: Option<&Path>,
    tenant_id: Option<&str>,
    mcp_host: Option<&McpHostClient>,
    cancel: &CancelToken,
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
            output:
                "resource_storage requires action ('list', 'search', 'read', 'write', 'stat', or 'mkdir')."
                    .into(),
            is_error: true,
        };
    };

    if is_native_gdrive_selector(selector) {
        return execute_native_gdrive(ctx, args, action, config_dir, mcp_host, cancel);
    }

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

    // Route native remote cloud drives (Baidu Netdisk, Quark, Aliyun, 123Pan, AList,
    // WebDAV/Nutstore, S3/OSS/COS/R2, OneDrive, Dropbox) directly over their native API
    // when configured, without requiring FUSE or rclone mounts.
    if let Some(driver) = item.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => item.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => item.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                item.has_secret()
                    && item
                        .endpoint
                        .as_deref()
                        .is_some_and(tofu_resource_fabric::hub::is_http_probeable)
            }
        };
        if can_use_native {
            return execute_native_cloud_drive(
                ctx, &item, driver, args, action, config_dir, mcp_host, cancel,
            );
        }
    }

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

    let mount_path = expand_tilde(raw_mount);
    let protected_dirs = resolve_protected_dirs(config_dir, data_root);
    let tenant_scope = match validate_tenant_mount_scope(tenant_id, ctx.owner_user_id) {
        Ok(scope) => scope,
        Err(err) => {
            return ToolRun::RefusedBeforeEntry {
                reason: err.message().into(),
            };
        }
    };
    let canonical_root =
        match resolve_allowed_mount_path(&mount_path, &protected_dirs, tenant_scope.as_deref()) {
            Ok(ResolvedMountPath::Existing(path)) if path.is_dir() => path,
            Ok(ResolvedMountPath::Existing(_)) => {
                return ToolRun::Finished {
                    output: format!(
                        "Mounted resource '{}' path '{}' is not a directory.",
                        item.name, raw_mount
                    ),
                    is_error: true,
                };
            }
            Ok(ResolvedMountPath::Missing) => {
                return ToolRun::Finished {
                    output: format!(
                        "Mounted resource '{}' is unavailable at '{}'.",
                        item.name, raw_mount
                    ),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::RefusedBeforeEntry {
                    reason: err.message().into(),
                };
            }
        };

    let raw_rel_input = args["path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let raw_rel = if raw_rel_input == "/" {
        "."
    } else if raw_rel_input.starts_with('/')
        && !Path::new(raw_rel_input).starts_with(&canonical_root)
    {
        let stripped = raw_rel_input.trim_start_matches('/');
        if stripped.is_empty() {
            "."
        } else {
            stripped
        }
    } else {
        raw_rel_input
    };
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
        "search" => {
            let query_str = args["query"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != ".")
                .unwrap_or("");
            if query_str.is_empty() {
                return ToolRun::Finished {
                    output: "resource_storage search requires a non-empty 'query'.".into(),
                    is_error: true,
                };
            }
            let max_entries = args["max_entries"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_MAX_ENTRIES)
                .clamp(1, MAX_ENTRIES);
            let needle = query_str.to_lowercase();
            let mut stack = vec![target.clone()];
            let mut entries = Vec::new();
            let mut visited_dirs = 0usize;
            while let Some(dir) = stack.pop() {
                if visited_dirs >= 256 || entries.len() >= max_entries {
                    break;
                }
                visited_dirs += 1;
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                for ent in rd.flatten() {
                    let path = ent.path();
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let meta = ent.metadata().ok();
                    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                    if name.to_lowercase().contains(&needle) {
                        let rel = path
                            .strip_prefix(&canonical_root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .into_owned();
                        entries.push(json!({
                            "name": name,
                            "path": format!("/{rel}"),
                            "kind": if is_dir { "dir" } else { "file" },
                            "size_bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        }));
                        if entries.len() >= max_entries {
                            break;
                        }
                    }
                    if is_dir && !name.starts_with('.') {
                        stack.push(path);
                    }
                }
            }
            ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "query": query_str,
                    "entries": entries,
                })
                .to_string(),
                is_error: false,
            }
        }
        "mkdir" => {
            if item.access_mode == Some(HubAccessMode::ReadOnly) {
                return ToolRun::RefusedBeforeEntry {
                    reason: format!(
                        "Resource '{}' is configured as read_only. Switch it to read_write in the Resource Hub to create folders.",
                        item.name
                    ),
                };
            }
            if let Err(err) = fs::create_dir_all(&target) {
                return ToolRun::Finished {
                    output: format!(
                        "Failed to create directory '{raw_rel}' in '{}': {err}",
                        item.name
                    ),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: json!({
                    "resource_id": item.id,
                    "resource_name": item.name,
                    "path": raw_rel,
                    "is_folder": true,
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    pub(in super::super) static MOUNT_ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(1);
    const SECRET: &[u8] = b"storage-tool-confinement-secret-01234";

    pub(in super::super) struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvGuard {
        pub(in super::super) fn set(key: &'static str, val: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }

        pub(in super::super) fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    struct TestDb {
        root: PathBuf,
        lease: Option<std::io::PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    impl TestDb {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-storage-confine-{label}-{}-{seq}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            fs::create_dir_all(&root).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut SECRET.to_vec()).unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner_id,
            }
        }

        fn client(&self) -> Arc<tofu_storage_client::StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    SECRET,
                    self.owner_id,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn seed_mount(
        client: &tofu_storage_client::StorageV2Client,
        owner: u64,
        id: &str,
        mount_path: &Path,
    ) {
        use tofu_resource_fabric::hub::HubCategory;
        let record = CustomResourceRecord {
            id: id.to_owned(),
            category: HubCategory::Storage,
            subtype: "local_folder".to_owned(),
            name: format!("Mount {id}"),
            provider: None,
            endpoint: None,
            mount_path: Some(mount_path.to_string_lossy().into_owned()),
            region: None,
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: None,
            tags: Vec::new(),
            notes: None,
            enabled: true,
            sealed_secret: None,
            last_probe: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };
        let key = CustomResourceRecord::storage_key(owner as i64, id);
        let value = serde_json::to_value(&record).unwrap();
        client
            .command(
                "record.put",
                json!({
                    "namespace": HUB_ITEMS_NAMESPACE,
                    "key": key,
                    "user_id": owner,
                    "value": value,
                    "expected_version": 0,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
    }

    #[test]
    fn resource_storage_refuses_protected_server_directories() {
        let _lock = MOUNT_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _g_data = EnvGuard::remove("TOFU_DATA_DIR");
        let _g_cfg = EnvGuard::remove("TOFU_CONFIG_DIR");
        let _g_logs = EnvGuard::remove("TOFU_LOGS_DIR");
        let _g_uploads = EnvGuard::remove("TOFU_UPLOADS_DIR");
        let _g_tenants = EnvGuard::remove("TOFU_TENANT_MOUNTS_ROOT");

        let db = TestDb::start("protected", 7);
        let client = db.client();
        let data_dir = db.root.join("srv").join("data");
        let config_dir = data_dir.join("config");
        let logs_dir = db.root.join("srv").join("logs");
        let uploads_dir = db.root.join("srv").join("uploads");
        let ok_dir = db.root.join("vault");
        let data_nested = data_dir.join("nested");
        for dir in [&config_dir, &data_nested, &logs_dir, &uploads_dir, &ok_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(ok_dir.join("note.md"), "hello").unwrap();

        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-s",
            task_id: "t-s",
            turn_id: "turn-s",
            call_id: "call-s",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cancel = CancelToken::new();

        for (id, path) in [
            ("cfg", config_dir.clone()),
            ("data", data_dir.clone()),
            ("data-nested", data_nested),
            ("data-sub", data_dir.join("absent")),
            ("logs", logs_dir.clone()),
            ("uploads", uploads_dir.clone()),
            ("ancestor", db.root.join("srv")),
        ] {
            seed_mount(&client, 7, id, &path);
            let run = execute(
                &ctx,
                &json!({"resource_id": id, "action": "list"}),
                Some(&config_dir),
                None,
                None,
                None,
                &cancel,
            );
            assert!(
                matches!(run, ToolRun::RefusedBeforeEntry { .. }),
                "expected RefusedBeforeEntry for {id} ({}), got {run:?}",
                path.display()
            );
            // Also rejected when config_dir is absent (no Colab wiring) and only data_root is set.
            let run_data_only = execute(
                &ctx,
                &json!({"resource_id": id, "action": "list"}),
                None,
                Some(&data_dir),
                None,
                None,
                &cancel,
            );
            assert!(
                matches!(run_data_only, ToolRun::RefusedBeforeEntry { .. }),
                "expected RefusedBeforeEntry via data_root for {id}, got {run_data_only:?}"
            );
        }

        seed_mount(&client, 7, "ok", &ok_dir);
        let ok_run = execute(
            &ctx,
            &json!({"resource_id": "ok", "action": "list"}),
            Some(&config_dir),
            Some(&data_dir),
            None,
            None,
            &cancel,
        );
        assert!(
            matches!(
                ok_run,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "expected allowed sibling mount to succeed, got {ok_run:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(data_dir.join("new-secret.txt"), ok_dir.join("hop_b")).unwrap();
            symlink(ok_dir.join("hop_b"), ok_dir.join("hop_a")).unwrap();
            let esc = execute(
                &ctx,
                &json!({"resource_id": "ok", "action": "write", "path": "hop_a", "content": "x"}),
                Some(&config_dir),
                Some(&data_dir),
                None,
                None,
                &cancel,
            );
            assert!(
                matches!(esc, ToolRun::Finished { is_error: true, .. }),
                "expected chained dangling symlink write to fail, got {esc:?}"
            );
            assert!(!data_dir.join("new-secret.txt").exists());
        }
    }

    #[test]
    fn resource_storage_enforces_tenant_mounts_root_fail_closed() {
        use tofu_resource_fabric::mount_confinement::{
            MOUNT_FORBIDDEN_MSG, MOUNT_FORBIDDEN_MULTITENANT_MSG, MOUNT_INVALID_TENANT_MSG,
            MOUNT_MULTITENANT_DISABLED_MSG, TENANT_MOUNTS_ROOT_ENV,
        };

        let _lock = MOUNT_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _g_data = EnvGuard::remove("TOFU_DATA_DIR");
        let _g_cfg = EnvGuard::remove("TOFU_CONFIG_DIR");
        let _g_logs = EnvGuard::remove("TOFU_LOGS_DIR");
        let _g_uploads = EnvGuard::remove("TOFU_UPLOADS_DIR");

        let db = TestDb::start("tenant", 7);
        let client = db.client();
        let data_dir = db.root.join("srv").join("data");
        let config_dir = data_dir.join("config");
        let outside = db.root.join("outside");
        let tenants = db.root.join("tenants");
        let my_drive = tenants.join("acme").join("u7").join("drive");
        let other_owner = tenants.join("acme").join("u8").join("drive");
        let other_tenant = tenants.join("beta").join("u7").join("drive");
        for dir in [
            &config_dir,
            &outside,
            &my_drive,
            &other_owner,
            &other_tenant,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        seed_mount(&client, 7, "mine", &my_drive);
        seed_mount(&client, 7, "other-owner", &other_owner);
        seed_mount(&client, 7, "other-tenant", &other_tenant);
        seed_mount(&client, 7, "outside", &outside);
        seed_mount(&client, 7, "data", &data_dir);
        seed_mount(&client, 7, "data-absent", &data_dir.join("absent"));

        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-t",
            task_id: "t-t",
            turn_id: "turn-t",
            call_id: "call-t",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let cancel = CancelToken::new();

        // Without TOFU_TENANT_MOUNTS_ROOT, even the caller's own tenant drive is refused.
        {
            let _unset = EnvGuard::remove(TENANT_MOUNTS_ROOT_ENV);
            let run = execute(
                &ctx,
                &json!({"resource_id": "mine", "action": "list"}),
                Some(&config_dir),
                Some(&data_dir),
                Some("acme"),
                None,
                &cancel,
            );
            assert_eq!(
                run,
                ToolRun::RefusedBeforeEntry {
                    reason: MOUNT_MULTITENANT_DISABLED_MSG.into(),
                }
            );
        }

        let _set = EnvGuard::set(TENANT_MOUNTS_ROOT_ENV, &tenants);
        for bad_tenant in ["..", ".", "acme/sub", r"acme\sub"] {
            let run = execute(
                &ctx,
                &json!({"resource_id": "mine", "action": "list"}),
                Some(&config_dir),
                Some(&data_dir),
                Some(bad_tenant),
                None,
                &cancel,
            );
            assert_eq!(
                run,
                ToolRun::RefusedBeforeEntry {
                    reason: MOUNT_INVALID_TENANT_MSG.into(),
                }
            );
        }

        for id in [
            "other-owner",
            "other-tenant",
            "outside",
            "data",
            "data-absent",
        ] {
            let run = execute(
                &ctx,
                &json!({"resource_id": id, "action": "list"}),
                Some(&config_dir),
                Some(&data_dir),
                Some("acme"),
                None,
                &cancel,
            );
            assert_eq!(
                run,
                ToolRun::RefusedBeforeEntry {
                    reason: MOUNT_FORBIDDEN_MULTITENANT_MSG.into(),
                },
                "expected uniform tenant refusal for {id}"
            );
        }

        let ok = execute(
            &ctx,
            &json!({"resource_id": "mine", "action": "list"}),
            Some(&config_dir),
            Some(&data_dir),
            Some("acme"),
            None,
            &cancel,
        );
        assert!(
            matches!(
                ok,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "expected own tenant drive to succeed, got {ok:?}"
        );

        // Single-tenant personal caller (`tenant_id: None`) remains unrestricted outside
        // protected server dirs even when TOFU_TENANT_MOUNTS_ROOT is set.
        let personal_ok = execute(
            &ctx,
            &json!({"resource_id": "outside", "action": "list"}),
            Some(&config_dir),
            Some(&data_dir),
            None,
            None,
            &cancel,
        );
        assert!(matches!(
            personal_ok,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));

        // A protected dir inside the tenant root is still blocked with MOUNT_FORBIDDEN_MSG.
        let nested_data = tenants.join("acme").join("u7").join("data");
        fs::create_dir_all(&nested_data).unwrap();
        seed_mount(&client, 7, "nested-data", &nested_data);
        let nested_refused = execute(
            &ctx,
            &json!({"resource_id": "nested-data", "action": "list"}),
            None,
            Some(&nested_data),
            Some("acme"),
            None,
            &cancel,
        );
        assert_eq!(
            nested_refused,
            ToolRun::RefusedBeforeEntry {
                reason: MOUNT_FORBIDDEN_MSG.into(),
            }
        );
    }
}
