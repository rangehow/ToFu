//! Publish immutable text files from the existing managed conversation root.
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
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

use super::{CancelToken, ProductionToolPort, StorageToolContext, ToolRun};

pub(in crate::engine) const NAME: &str = "publish_response_file";

pub(in crate::engine) struct PublicationRoot {
    pub(in crate::engine) path: PathBuf,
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

pub(in crate::engine) fn specification() -> Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let schema = serde_json::from_str(include_str!(
            "../../../../../contracts/rich_response_v1.schema.json"
        ))
        .expect("rich response schema");
        let mut spec = crate::tools_catalog::deep_tools_part2::rich_response_build_tools(&schema)
            .as_array()
            .and_then(|specs| specs.iter().find(|spec| spec["function"]["name"] == NAME))
            .cloned()
            .expect("publish_response_file tool contract");
        spec["function"]["description"] = json!(
            "Publish an existing .txt, .md or .markdown file from this conversation's verified local workspace. Returns a download URL and verified byte count and hash. Never publish private files without user authorization."
        );
        spec
    })
    .clone()
}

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

fn same_snapshot(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.nlink() == second.nlink()
        && first.len() == second.len()
        && (first.mtime(), first.mtime_nsec()) == (second.mtime(), second.mtime_nsec())
        && (first.ctime(), first.ctime_nsec()) == (second.ctime(), second.ctime_nsec())
}

fn read_snapshot(path: &Path, cancel: &CancelToken) -> io::Result<Vec<u8>> {
    let mut source = open_file_without_links(path)?;
    let original = source.metadata()?;
    // A second name may refer to an inode outside the verified workspace.
    if !original.is_file() || original.nlink() != 1 {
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
    let conversation = json!({"conv_id":ctx.conversation_id,"include_messages":false});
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
