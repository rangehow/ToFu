//! Read queued originals from the authenticated owner's registered workspaces.

use crate::routes::{folders::list_owned_folders, router, NativeRoutes};
use serde_json::{json, Map, Value};
use std::{io, path::Path};
use tofu_channels_router::channels::attachments::{classify, size_below_bytes};
use tofu_resource_fabric::migration::{FileAccess, ScopedFilesystem};

mod worker;

pub(super) use worker::read as read_worker;

const UNAVAILABLE: &str = "attachment_unavailable";
const UNKNOWN_PROJECT: &str = "attachment_project_unknown";
pub(super) const UNKNOWN_WORKER: &str = "attachment_worker_unknown";
const CHANGED: &str = "attachment_changed";

#[derive(PartialEq, Eq)]
enum Registration {
    Folder,
    Coordination { revision: i64, coordinator: String },
}

async fn registration(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Option<Registration>, &'static str> {
    let folders = list_owned_folders(routes, owner)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if folders.iter().any(|folder| {
        folder["projectPaths"]
            .as_array()
            .is_some_and(|paths| paths.iter().any(|root| root.as_str() == Some(project)))
    }) {
        return Ok(Some(Registration::Folder));
    }
    let binding = router::read_coordination_binding(routes, owner, project)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if binding.project_path != project
        || binding.revision <= 0
        || binding.availability != "available"
        || binding.conversation_id.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(Registration::Coordination {
        revision: binding.revision,
        coordinator: binding.conversation_id,
    }))
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    source: &Map<String, Value>,
    record: &Map<String, Value>,
) -> Result<(Vec<u8>, String), &'static str> {
    let project = source
        .get("project")
        .and_then(Value::as_str)
        .ok_or(UNAVAILABLE)?;
    if single_root(source)? != project {
        return Err(UNAVAILABLE);
    }
    read_registered(routes, owner, project, source, record).await
}

pub(super) fn is_conversation_source(origin: &Value, source: &Map<String, Value>) -> bool {
    origin["kind"] == "tool" && !source.contains_key("artifact") && single_root(source).is_ok()
}

pub(super) async fn read_conversation(
    routes: &NativeRoutes,
    owner: i64,
    origin: &Value,
    source: &Map<String, Value>,
    record: &Map<String, Value>,
) -> Result<(Vec<u8>, String), &'static str> {
    let origin_id = |key: &str| {
        origin[key]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(UNAVAILABLE)
    };
    let conversation = origin_id("conversationId")?;
    let turn = origin_id("turnId")?;
    let project = single_root(source)?;
    authorize_conversation_project(routes, owner, conversation, turn, project).await?;
    let image = read_registered(routes, owner, project, source, record).await?;
    authorize_conversation_project(routes, owner, conversation, turn, project).await?;
    Ok(image)
}

async fn authorize_conversation_project(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn: &str,
    project: &str,
) -> Result<(), &'static str> {
    let (metadata, source_turn) = tokio::try_join!(
        routes.query("conversation.get", payload(json!({
            "user_id":owner,"conv_id":conversation,"derive_messages":false,
        }))),
        routes.query("turn.get", payload(json!({
            "user_id":owner,"conversation_id":conversation,"turn_id":turn,"include_projection":false,
        }))),
    ).map_err(|_| UNAVAILABLE)?;
    if source_turn["turnId"] != turn || source_turn["conversationId"] != conversation {
        return Err(UNAVAILABLE);
    }
    if metadata["metadata"]["settings"]["projectPath"] != project {
        return Err(UNKNOWN_PROJECT);
    }
    Ok(())
}

async fn read_registered(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    source: &Map<String, Value>,
    record: &Map<String, Value>,
) -> Result<(Vec<u8>, String), &'static str> {
    let root = Path::new(project);
    if !root.is_absolute()
        || root == Path::new("/")
        || root == Path::new(&router::router_home_location(routes, owner))
        || root == Path::new(&router::watchdog_location(routes, owner))
    {
        return Err(UNKNOWN_PROJECT);
    }
    let authorized = registration(routes, owner, project)
        .await?
        .ok_or(UNKNOWN_PROJECT)?;
    let image = capture(root, source, record).await?;
    if registration(routes, owner, project).await?.as_ref() != Some(&authorized) {
        return Err(UNKNOWN_PROJECT);
    }
    image.verify(record)
}

fn payload(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(payload) => payload,
        _ => unreachable!("query payload is an object"),
    }
}

fn single_root(source: &Map<String, Value>) -> Result<&str, &'static str> {
    match source
        .get("roots")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    {
        Some([root]) => root.as_str().ok_or(UNAVAILABLE),
        _ => Err(UNAVAILABLE),
    }
}

struct CapturedImage {
    bytes: Vec<u8>,
    digest: String,
    mime: String,
}

impl CapturedImage {
    fn verify(self, record: &Map<String, Value>) -> Result<(Vec<u8>, String), &'static str> {
        if record.get("sha256").and_then(Value::as_str) != Some(self.digest.as_str())
            || record.get("size").and_then(Value::as_u64) != Some(self.bytes.len() as u64)
        {
            return Err(CHANGED);
        }
        Ok((self.bytes, self.mime))
    }
}

async fn capture(
    root: &Path,
    source: &Map<String, Value>,
    record: &Map<String, Value>,
) -> Result<CapturedImage, &'static str> {
    let file = Path::new(
        source
            .get("path")
            .and_then(Value::as_str)
            .ok_or(UNAVAILABLE)?,
    );
    let relative = file
        .strip_prefix(root)
        .map_err(|_| UNAVAILABLE)?
        .to_str()
        .ok_or(UNAVAILABLE)?;
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(UNAVAILABLE)?;
    let (kind, mime) = classify(name).map_err(|_| UNAVAILABLE)?;
    if kind != "image"
        || record.get("type").and_then(Value::as_str) != Some(mime.as_str())
        || record.get("name").and_then(Value::as_str) != Some(name)
    {
        return Err(UNAVAILABLE);
    }
    let max_bytes = usize::try_from(size_below_bytes())
        .ok()
        .and_then(|size| size.checked_sub(1))
        .ok_or(UNAVAILABLE)?;
    let root = root.to_path_buf();
    let relative = relative.to_owned();
    let (bytes, digest) = tokio::task::spawn_blocking(move || {
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read(requested) if requested == relative => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        ScopedFilesystem::open(&root, &authorize)?.capture_binary_file(&relative, max_bytes)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
    .map_err(|_| UNAVAILABLE)?;
    Ok(CapturedImage {
        bytes,
        digest,
        mime,
    })
}
