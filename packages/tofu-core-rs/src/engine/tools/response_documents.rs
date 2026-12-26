//! Publish immutable text files from the existing managed conversation root.
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::fs::{MetadataExt, OpenOptionsExt},
};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report_files::ReportAttachment;
use tofu_conversation_sync::{
    execution_identity::{validate_restore_execution_identity, IdentityContract},
    workspace::verify_workspace_binding,
};
use tofu_storage_client::{StorageBackend, StorageV2Client};

use super::super::evidence_ledger::{safe_http_url, MediaDraft};
use super::{fs_ops, CancelToken, ProductionToolPort, StorageToolContext, ToolRun};

pub(in crate::engine) const NAME: &str = "publish_response_file";
pub(in crate::engine) const ASSET_NAME: &str = "publish_response_asset";
pub(in crate::engine) const RICH_RESPONSE_NAME: &str = "publish_rich_response";

pub(in crate::engine) struct PublicationRoot {
    pub(in crate::engine) path: PathBuf,
    pub(in crate::engine) data_root: PathBuf,
    created_at_ms: u64,
}

impl PublicationRoot {
    pub(in crate::engine) fn verify(
        root: &Path,
        owner: u64,
        conversation: &str,
        client: &StorageV2Client,
        config: &Map<String, Value>,
        created_at_ms: Option<u64>,
    ) -> Option<Self> {
        let attended_coordinator = config
            .get("sessionRole")
            .or_else(|| config.get("session_role"))
            .and_then(Value::as_str)
            .is_some_and(|role| {
                super::SessionRole::parse(role) == super::SessionRole::AttendedCoordinator
            });
        if config.get("chatMode").and_then(Value::as_str) != Some("chat")
            || (!ProductionToolPort::permits_resource_execution(config) && !attended_coordinator)
        {
            return None;
        }
        let path = verified_attended_workspace(root, owner, conversation, client, config)
            .or_else(|| verified_project_workspace(owner, client, config))?;
        Some(Self {
            path,
            data_root: root.to_path_buf(),
            created_at_ms: created_at_ms.filter(|ms| *ms > 0)?,
        })
    }
}

/// Verify the accepted attended execution identity before trusting any
/// workspace path in the attempt config.
fn verified_execution_identity(
    owner: u64,
    client: &StorageV2Client,
    config: &Map<String, Value>,
) -> Option<()> {
    static IDENTITY: OnceLock<IdentityContract> = OnceLock::new();
    let contract = IDENTITY.get_or_init(|| {
        IdentityContract::from_value(
            &serde_json::from_str(include_str!(
                "../../../../../contracts/conversation_execution_identity_v1.json"
            ))
            .expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    });
    if owner != client.owner_id() || !config.contains_key(&contract.config_key) {
        return None;
    }
    let owner = i64::try_from(owner).ok()?;
    let principal = validate_restore_execution_identity(contract, config, owner).ok()?;
    let tenant = match client.backend() {
        StorageBackend::Sqlite => None,
        StorageBackend::TofuDb | StorageBackend::Postgres => Some(client.tenant_id()?.to_string()),
    };
    (principal["kind"] == "user" && principal["tenant_id"].as_str() == tenant.as_deref())
        .then_some(())
}

/// An admitted project-folder chat keeps its workspace outside the server data
/// root. Admission canonicalizes that root and records it as both `workspace`
/// and `projectPath`; anything else is not a verified conversation root.
fn verified_project_workspace(
    owner: u64,
    client: &StorageV2Client,
    config: &Map<String, Value>,
) -> Option<PathBuf> {
    verified_execution_identity(owner, client, config)?;
    let workspace = config.get("workspace")?.as_str()?;
    if config.get("projectPath").and_then(Value::as_str) != Some(workspace) {
        return None;
    }
    let path = Path::new(workspace);
    let canonical = path.canonicalize().ok()?;
    (canonical == path && canonical.is_dir()).then_some(canonical)
}

pub(in crate::engine) fn verified_attended_workspace(
    root: &Path,
    owner: u64,
    conversation: &str,
    client: &StorageV2Client,
    config: &Map<String, Value>,
) -> Option<PathBuf> {
    verified_execution_identity(owner, client, config)?;
    let tenant = match client.backend() {
        StorageBackend::Sqlite => None,
        StorageBackend::TofuDb | StorageBackend::Postgres => Some(client.tenant_id()?.to_string()),
    };
    let tenant_key = format!(
        "{:x}",
        Sha256::digest(tenant.as_deref().unwrap_or_default())
    );
    let runtime_base = root
        .canonicalize()
        .ok()?
        .join("conversation-tenants")
        .join(tenant_key);
    let owner = i64::try_from(owner).ok()?;
    verify_workspace_binding(config, runtime_base.to_str()?, conversation, owner, false)
        .ok()
        .map(PathBuf::from)
}

fn cached_rich_response_specs() -> &'static Vec<Value> {
    static SPECS: OnceLock<Vec<Value>> = OnceLock::new();
    SPECS.get_or_init(|| {
        let schema = serde_json::from_str(include_str!(
            "../../../../../contracts/rich_response_v1.schema.json"
        ))
        .expect("rich response schema");
        crate::tools_catalog::rich_response::rich_response_build_tools(&schema)
            .as_array()
            .cloned()
            .expect("rich response tool array")
    })
}

pub(in crate::engine) fn specification() -> Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let mut spec = cached_rich_response_specs()
            .iter()
            .find(|spec| spec["function"]["name"] == NAME)
            .cloned()
            .expect("publish_response_file tool contract");
        spec["function"]["description"] = json!(
            "Publish an existing .txt, .md or .markdown file from this conversation's verified local workspace. Returns a download URL and verified byte count and hash. Never publish private files without user authorization."
        );
        spec
    })
    .clone()
}

pub(in crate::engine) fn asset_specification() -> Value {
    cached_rich_response_specs()
        .iter()
        .find(|spec| spec["function"]["name"] == ASSET_NAME)
        .cloned()
        .expect("publish_response_asset tool contract")
}

pub(in crate::engine) fn rich_response_specification() -> Value {
    cached_rich_response_specs()
        .iter()
        .find(|spec| spec["function"]["name"] == RICH_RESPONSE_NAME)
        .cloned()
        .expect("publish_rich_response tool contract")
}

#[cfg(unix)]
fn open_file_without_links(path: &Path) -> io::Result<File> {
    let mut components = path.components().peekable();
    if components.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut directory = File::open("/")?;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
        let flags = if components.peek().is_some() {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
        directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | flags)
            .open(path)?;
    }
    Ok(directory)
}

#[cfg(not(unix))]
fn open_file_without_links(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut current = PathBuf::new();
    let mut components = path.components().peekable();
    let mut saw_normal = false;
    while let Some(component) = components.next() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                if saw_normal {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                current.push(component.as_os_str());
            }
            Component::Normal(name) => {
                saw_normal = true;
                current.push(name);
                let meta = std::fs::symlink_metadata(&current)?;
                if meta.file_type().is_symlink() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                #[cfg(windows)]
                if (meta.file_attributes() & crate::engine::win32::FILE_ATTRIBUTE_REPARSE_POINT)
                    != 0
                {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if components.peek().is_some() {
                    if !meta.file_type().is_dir() {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                } else if !meta.file_type().is_file() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
    }
    if !saw_normal {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    opts.custom_flags(crate::engine::win32::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = opts.open(&current)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    if (meta.file_attributes() & crate::engine::win32::FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn same_snapshot(first: &Metadata, second: &Metadata) -> bool {
    #[cfg(unix)]
    {
        first.dev() == second.dev()
            && first.ino() == second.ino()
            && first.nlink() == second.nlink()
            && first.len() == second.len()
            && (first.mtime(), first.mtime_nsec()) == (second.mtime(), second.mtime_nsec())
            && (first.ctime(), first.ctime_nsec()) == (second.ctime(), second.ctime_nsec())
    }
    #[cfg(windows)]
    {
        first.len() == second.len()
            && first.last_write_time() == second.last_write_time()
            && first.creation_time() == second.creation_time()
            && first.file_attributes() == second.file_attributes()
    }
    #[cfg(not(any(unix, windows)))]
    {
        first.len() == second.len() && first.modified().ok() == second.modified().ok()
    }
}

fn read_snapshot(path: &Path, cancel: &CancelToken) -> io::Result<Vec<u8>> {
    let mut source = open_file_without_links(path)?;
    let original = source.metadata()?;
    // A second name may refer to an inode outside the verified workspace.
    #[cfg(unix)]
    let invalid_file = !original.is_file() || original.nlink() != 1;
    #[cfg(windows)]
    let invalid_file = !original.is_file()
        || (original.file_attributes() & crate::engine::win32::FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    #[cfg(not(any(unix, windows)))]
    let invalid_file = !original.is_file();
    if invalid_file {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let read = source.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    if bytes.len() as u64 != original.len()
        || !same_snapshot(&original, &source.metadata()?)
        || !same_snapshot(&original, &open_file_without_links(path)?.metadata()?)
    {
        return Err(io::Error::other("Response file changed while being read"));
    }
    Ok(bytes)
}

fn resolve_file(root: &PublicationRoot, path: &Value) -> Option<PathBuf> {
    tofu_core_utils::artifacts::resolve_snapshot_path(&json!({"path": path, "roots": [root.path]}))
        .ok()?["candidate"]
        .as_str()
        .map(PathBuf::from)
}

pub(super) fn prepare_report_file(
    root: &PublicationRoot,
    path: &str,
    cancel: &CancelToken,
) -> Result<ReportAttachment, ToolRun> {
    let refuse = |reason: &str| ToolRun::RefusedBeforeEntry {
        reason: reason.to_owned(),
    };
    if cancel.is_cancelled() {
        return Err(ToolRun::Cancelled { entered: false });
    }
    let source = resolve_file(root, &json!(path))
        .ok_or_else(|| refuse("Report file is outside the verified conversation workspace"))?;
    let filename = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| refuse("Invalid report filename"))?;
    let bytes = match read_snapshot(&source, cancel) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {
            return Err(ToolRun::Cancelled { entered: false });
        }
        Err(_) => {
            return Err(refuse(
                "Report file is not an unchanged regular workspace file",
            ))
        }
    };
    let (format, info) = tofu_core_utils::artifacts::response_file_info(&bytes, filename)
        .map_err(|_| refuse("Report file is unsupported or malformed"))?;
    let content = if format == "file" {
        tofu_core_utils::artifacts::response_file_envelope(
            &json!({"data_b64": STANDARD.encode(bytes)}),
        )
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| refuse("Report file could not be encoded"))?
    } else {
        String::from_utf8(bytes).map_err(|_| refuse("Report document is not UTF-8"))?
    };
    Ok(ReportAttachment {
        path: path.to_owned(),
        format: format.to_owned(),
        content,
        info,
    })
}

pub(super) fn publish(
    root: &PublicationRoot,
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    let error = |message: &str| ToolRun::Finished {
        output: format!("Error: {message}"),
        is_error: true,
    };
    let cancelled = || ToolRun::Cancelled { entered: false };
    if cancel.is_cancelled() {
        return cancelled();
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let conversation = json!({"conv_id":ctx.conversation_id,"derive_messages":false});
    if !matches!(
        ctx.client
            .query("conversation.get", conversation.as_object(), None, None),
        Ok(Value::Object(_))
    ) {
        return error("The publication conversation is unavailable");
    }
    let Some(path) = resolve_file(root, &args["path"]) else {
        return error("File outside the verified conversation workspace");
    };
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
        return error("Invalid response filename");
    };
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "txt" | "md" | "markdown"
            )
        })
    {
        return error("This publisher accepts plain text and Markdown files");
    }
    let title = args
        .get("title")
        .cloned()
        .unwrap_or_else(|| json!(filename));
    if tofu_core_utils::artifacts::validate_publish_title(&json!({"title":title})).is_err() {
        return error("Invalid response file title");
    }
    let bytes = match read_snapshot(&path, cancel) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::Interrupted => return cancelled(),
        Err(_) => return error("Response file is not an unchanged regular workspace file"),
    };
    let Ok((format, info)) = tofu_core_utils::artifacts::response_file_info(&bytes, filename)
    else {
        return error("Response file must be complete, nonempty UTF-8 text");
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return error("Invalid UTF-8 response file");
    };
    let mut stored_info = info.clone();
    stored_info.insert("ownerUserId".into(), json!(ctx.owner_user_id));
    let cmd = ctx.cmd_id("publish-response-file");
    let id = format!("file-{}", cmd.rsplit(':').next().unwrap_or_default());
    let payload = json!({
        "user_id":ctx.owner_user_id,"artifact_id":id, "conv_id":ctx.conversation_id,
        "task_id":ctx.task_id,"source":"response_file","format":format,"title":title,
        "content":text,"meta":{"responseFile":stored_info},"created_at":root.created_at_ms,
    });
    if cancel.is_cancelled() {
        return cancelled();
    }
    let created = match ctx
        .client
        .command("artifact.create", payload.as_object(), Some(&cmd), None)
    {
        Ok(created) => created,
        Err(error) if error.retryable && !error.request_not_dispatched => {
            return ToolRun::LostAfterEntry {
                detail: "Response file publication did not return a durable receipt".into(),
            };
        }
        Err(error) => return super::storage_tools::storage_err_run(NAME, error),
    };
    let Ok(receipt) = tofu_core_utils::artifacts::build_publish_receipt(&json!({
        "row":created["artifact"], "format":format, "info":info, "user_id":ctx.owner_user_id,
    })) else {
        return error("Response file collides with incompatible saved evidence");
    };
    ToolRun::Finished {
        output: receipt.to_string(),
        is_error: false,
    }
}

fn sniff_image_dimensions(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" => {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            (w > 0 && h > 0).then_some((w, h))
        }
        "image/gif" if bytes.len() >= 10 => {
            let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
            let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
            (w > 0 && h > 0).then_some((w, h))
        }
        "image/webp"
            if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" =>
        {
            match &bytes[12..16] {
                b"VP8X" => {
                    let w = 1
                        + (u32::from(bytes[24])
                            | (u32::from(bytes[25]) << 8)
                            | (u32::from(bytes[26]) << 16));
                    let h = 1
                        + (u32::from(bytes[27])
                            | (u32::from(bytes[28]) << 8)
                            | (u32::from(bytes[29]) << 16));
                    Some((w, h))
                }
                b"VP8 " if bytes[23..26] == [0x9D, 0x01, 0x2A] => {
                    let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
                    let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
                    (w > 0 && h > 0).then_some((w, h))
                }
                b"VP8L" if bytes[20] == 0x2F => {
                    let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                    let w = (bits & 0x3FFF) + 1;
                    let h = ((bits >> 14) & 0x3FFF) + 1;
                    Some((w, h))
                }
                _ => None,
            }
        }
        "image/jpeg" if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 => {
            let mut i = 2usize;
            while i + 9 < bytes.len() {
                if bytes[i] != 0xFF {
                    i += 1;
                    continue;
                }
                while i < bytes.len() && bytes[i] == 0xFF {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
                let marker = bytes[i];
                i += 1;
                if matches!(marker, 0xD8 | 0xD9 | 0x01) || (0xD0..=0xD7).contains(&marker) {
                    continue;
                }
                if i + 2 > bytes.len() {
                    break;
                }
                let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
                if seg_len < 2 || i + seg_len > bytes.len() {
                    break;
                }
                if matches!(
                    marker,
                    0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB
                ) && seg_len >= 7
                {
                    let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                    let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                    return (w > 0 && h > 0).then_some((w, h));
                }
                i += seg_len;
            }
            None
        }
        _ => None,
    }
}

fn asset_ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

/// Publish a verified raster image (PNG/JPEG/WebP/GIF) from the conversation's
/// verified workspace into owner-scoped `/api/response-assets/{assetId}` storage
/// and return a compact receipt plus a [`MediaDraft`] for the Turn `evidenceLedger`.
pub(super) fn publish_asset(
    root: &PublicationRoot,
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> (ToolRun, Option<MediaDraft>) {
    let error = |message: &str| {
        (
            ToolRun::Finished {
                output: format!("Error: {message}"),
                is_error: true,
            },
            None,
        )
    };
    if cancel.is_cancelled() {
        return (ToolRun::Cancelled { entered: false }, None);
    }
    if let Err(refused) = ctx.verify_owner() {
        return (refused, None);
    }
    let conversation = json!({"conv_id": ctx.conversation_id, "derive_messages": false});
    if !matches!(
        ctx.client
            .query("conversation.get", conversation.as_object(), None, None),
        Ok(Value::Object(_))
    ) {
        return error("The publication conversation is unavailable");
    }
    let Some(path) = resolve_file(root, &args["path"]) else {
        return error("Image path is outside the verified conversation workspace");
    };
    let alt = args
        .get("alt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(1000).collect::<String>())
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Published image")
                .to_owned()
        });
    let bytes = match read_snapshot(&path, cancel) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {
            return (ToolRun::Cancelled { entered: false }, None);
        }
        Err(_) => return error("Image file is not an unchanged regular workspace file"),
    };
    if bytes.is_empty() {
        return error("Image file is empty");
    }
    let Some(mime) = tofu_tasks::message_builder::sniff_image_mime_from_bytes(&bytes) else {
        return error("Only PNG, JPEG, WebP, and GIF raster images are supported");
    };
    let Some(ext) = asset_ext_for_mime(mime) else {
        return error("Unsupported image format");
    };
    let Some((width, height)) = sniff_image_dimensions(mime, &bytes) else {
        return error("Image dimensions could not be verified from header");
    };
    let sha256 = hex::encode(Sha256::digest(&bytes));
    // Dot-free schema-safe identifier (`^[A-Za-z0-9_-]{1,64}$`) compatible with
    // `contracts/rich_response_v1.schema.json` and `/api/response-assets/{assetId}`.
    let asset_id = format!("asset_{}_{}", &sha256[..24], ext);
    let asset_dir = root
        .data_root
        .join("knowledge-files")
        .join(ctx.owner_user_id.to_string())
        .join("assets");
    let asset_path = asset_dir.join(&asset_id);
    if !asset_path.is_file() {
        if let Err(err) = fs_ops::atomic_write_file(&asset_path, &bytes) {
            return error(&format!("Failed to persist response asset: {err}"));
        }
    }
    let url = format!("/api/response-assets/{asset_id}");
    let envelope = json!({
        "version": 1,
        "data": STANDARD.encode(&bytes),
    })
    .to_string();
    let meta = json!({
        "responseAsset": {
            "version": 1,
            "ownerUserId": ctx.owner_user_id,
            "mime": mime,
            "width": width,
            "height": height,
            "sizeBytes": bytes.len(),
            "sha256": sha256,
            "alt": alt,
            "url": url,
        }
    });
    let cmd = ctx.cmd_id("publish-response-asset");
    let payload = json!({
        "user_id": ctx.owner_user_id,
        "artifact_id": asset_id,
        "conv_id": ctx.conversation_id,
        "task_id": ctx.task_id,
        "source": "response_asset",
        "format": "json",
        "title": alt,
        "content": envelope,
        "meta": meta,
        "created_at": root.created_at_ms,
    });
    if cancel.is_cancelled() {
        return (ToolRun::Cancelled { entered: false }, None);
    }
    // Best-effort durable artifact mirror (content-addressed IDs may already exist).
    let _ = ctx
        .client
        .command("artifact.create", payload.as_object(), Some(&cmd), None);

    let receipt = json!({
        "ok": true,
        "assetId": asset_id,
        "url": url,
        "mime": mime,
        "width": width,
        "height": height,
        "sizeBytes": bytes.len(),
        "sha256": sha256,
        "alt": alt,
    });
    let draft = MediaDraft {
        asset_id: Some(asset_id),
        url: Some(url),
        alt,
        caption: args
            .get("caption")
            .and_then(Value::as_str)
            .map(str::to_owned),
        mime: Some(mime.to_owned()),
        width: Some(width),
        height: Some(height),
        source_id: None,
    };
    (
        ToolRun::Finished {
            output: receipt.to_string(),
            is_error: false,
        },
        Some(draft),
    )
}

fn is_valid_rich_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validate and publish a native `rich_response_v1` payload.
///
/// Dual-channel design:
/// - **Frontend side-channel (`Option<Value>`)**: carries `{ "richResponse": payload }`
///   directly onto `toolRounds[i].results` so `projectRichToolResult` renders the
///   full interactive workspace natively without echoing JSON back to the model.
/// - **Model return (`ToolRun::Finished.output`)**: compact ~25-token receipt
///   confirming title & block IDs so subsequent rounds never re-read verbose UI JSON.
pub(super) fn publish_rich_response(
    root: &PublicationRoot,
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> (ToolRun, Option<Value>) {
    let error = |message: &str| {
        (
            ToolRun::Finished {
                output: format!("Error: {message}"),
                is_error: true,
            },
            None,
        )
    };
    if cancel.is_cancelled() {
        return (ToolRun::Cancelled { entered: false }, None);
    }
    if let Err(refused) = ctx.verify_owner() {
        return (refused, None);
    }
    let Some(payload) = args.get("payload").and_then(Value::as_object) else {
        return error("publish_rich_response requires a JSON object `payload`");
    };
    if payload.get("version").and_then(Value::as_u64) != Some(1) {
        return error("payload.version must be 1");
    }
    let Some(title) = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 200)
    else {
        return error("payload.title must be a non-empty string (<= 200 chars)");
    };
    let Some(blocks) = payload
        .get("blocks")
        .and_then(Value::as_array)
        .filter(|b| !b.is_empty())
    else {
        return error("payload.blocks must be a non-empty array");
    };
    let mut seen_ids = std::collections::HashSet::new();
    let mut block_summary = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(obj) = block.as_object() else {
            return error("every entry in payload.blocks must be an object");
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return error("every block requires a string `type`");
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_valid_rich_id(id))
        else {
            return error("every block requires a valid `id` matching ^[A-Za-z0-9_-]{1,64}$");
        };
        if !seen_ids.insert(id.to_owned()) {
            return error(&format!("duplicate rich block id: {id}"));
        }
        if kind == "citations" {
            let Some(sources) = obj
                .get("sources")
                .and_then(Value::as_array)
                .filter(|s| !s.is_empty())
            else {
                return error("citations block requires a non-empty `sources` array");
            };
            for source in sources {
                let Some(url) = source.get("url").and_then(Value::as_str) else {
                    return error("every citation source requires a string `url`");
                };
                if safe_http_url(url).is_none() {
                    return error(&format!("unsafe citation URL rejected: {url}"));
                }
            }
        }
        if kind == "image_gallery" {
            let Some(images) = obj
                .get("images")
                .and_then(Value::as_array)
                .filter(|imgs| !imgs.is_empty())
            else {
                return error("image_gallery block requires a non-empty `images` array");
            };
            for img in images {
                let Some(img_id) = img.get("id").and_then(Value::as_str) else {
                    return error("image_gallery item requires an owned `id`");
                };
                if !is_valid_rich_id(img_id) {
                    return error(&format!("invalid image_gallery asset id: {img_id}"));
                }
            }
        }
        block_summary.push(format!("{kind}:{id}"));
    }

    let payload_val = Value::Object(payload.clone());
    let cmd = ctx.cmd_id("publish-rich-response");
    let artifact_id = format!("rich-{}", cmd.rsplit(':').next().unwrap_or_default());
    let record = json!({
        "user_id": ctx.owner_user_id,
        "artifact_id": artifact_id,
        "conv_id": ctx.conversation_id,
        "task_id": ctx.task_id,
        "source": "rich_response",
        "format": "json",
        "title": title,
        "content": payload_val.to_string(),
        "meta": {
            "richResponse": {
                "version": 1,
                "blockCount": blocks.len(),
                "blocks": block_summary,
            }
        },
        "created_at": root.created_at_ms,
    });
    let _ = ctx
        .client
        .command("artifact.create", record.as_object(), Some(&cmd), None);

    let model_receipt = json!({
        "ok": true,
        "published": true,
        "artifactId": artifact_id,
        "title": title,
        "blocks": block_summary,
    });
    let frontend_row = json!({
        "type": "rich_response",
        "artifactId": artifact_id,
        "title": title,
        "richResponse": payload_val,
    });
    (
        ToolRun::Finished {
            output: model_receipt.to_string(),
            is_error: false,
        },
        Some(frontend_row),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use tofu_db::protocol::{read_frame, write_frame, Message, Response};
    use tofu_storage_client::ClientConfig;

    #[test]
    fn webp_header_dimensions_respect_encoding_and_truncation() {
        let mut bytes = [0u8; 30];
        bytes[..4].copy_from_slice(b"RIFF");
        bytes[8..16].copy_from_slice(b"WEBPVP8X");
        let dimensions = |data: &[u8]| sniff_image_dimensions("image/webp", data);
        assert_eq!(dimensions(&bytes[..29]), None);
        assert_eq!(dimensions(&bytes), Some((1, 1)));
        bytes[15] = b'L';
        assert_eq!(dimensions(&bytes), None);
        bytes[20] = 0x2F;
        assert_eq!(dimensions(&bytes), Some((1, 1)));
        bytes[15] = b' ';
        bytes[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        assert_eq!(dimensions(&bytes), None);
    }

    #[test]
    fn publish_and_publish_asset_use_derive_messages_false() {
        let dir = std::env::temp_dir().join(format!("tofu-resp-docs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let (mut writer, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(writer.try_clone().unwrap());
            let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
                return;
            };
            let _ = write_frame(
                &mut writer,
                &Message::Response(Response {
                    correlation_id: hello.correlation_id,
                    schema_id: hello.schema_ids[0],
                    payload: Vec::new(),
                    status: 0,
                    error_code: None,
                    error_message: None,
                    retryable: false,
                }),
            );
            while let Ok(Message::Request(req)) = read_frame(&mut reader) {
                let payload: Value = serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
                seen_srv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((req.operation.clone(), payload.clone()));
                let bad = req.operation == "conversation.get"
                    && (payload.get("include_messages").is_some()
                        || payload.get("derive_messages") != Some(&json!(false)));
                let resp = if bad {
                    Response {
                        correlation_id: req.correlation_id,
                        schema_id: req.schema_id,
                        payload: Vec::new(),
                        status: 1,
                        error_code: Some("database_protocol_error".into()),
                        error_message: Some("rejected".into()),
                        retryable: false,
                    }
                } else {
                    Response {
                        correlation_id: req.correlation_id,
                        schema_id: req.schema_id,
                        payload: serde_json::to_vec(&json!({"metadata": {"id": "conv-1"}}))
                            .unwrap(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    }
                };
                if write_frame(&mut writer, &Message::Response(resp)).is_err() {
                    break;
                }
            }
        });

        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                b"0123456789abcdef0123456789abcdef",
                7,
                Some(1),
            ))
            .unwrap(),
        );
        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv-1",
            task_id: "task-1",
            turn_id: "turn-1",
            call_id: "call-1",
            frame_id: 1,
            pending_subframe_folds: None,
        };
        let root = PublicationRoot {
            path: dir.clone(),
            data_root: dir.clone(),
            created_at_ms: 1_000,
        };
        let cancel = CancelToken::new();

        // Both callers must pass `conversation.get` and proceed to path validation.
        match publish(&root, &ctx, &json!({"path": "../escape.txt"}), &cancel) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(
                    output.contains("File outside"),
                    "expected conversation.get to pass before path check, got: {output}"
                );
            }
            other => panic!("unexpected publish result: {other:?}"),
        }
        match publish_asset(&root, &ctx, &json!({"path": "../escape.png"}), &cancel) {
            (ToolRun::Finished { output, is_error }, None) => {
                assert!(is_error);
                assert!(
                    output.contains("Image path is outside"),
                    "expected conversation.get to pass before path check, got: {output}"
                );
            }
            other => panic!("unexpected publish_asset result: {other:?}"),
        }
        drop(client);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();

        let calls = seen.lock().unwrap_or_else(|e| e.into_inner());
        let gets: Vec<&Value> = calls
            .iter()
            .filter(|(op, _)| op == "conversation.get")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(gets.len(), 2, "expected 2 conversation.get calls: {gets:?}");
        for payload in gets {
            assert!(payload.get("include_messages").is_none(), "{payload}");
            assert_eq!(payload["derive_messages"], false, "{payload}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
