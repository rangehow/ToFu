//! Read queued originals from the authenticated owner's registered local project.

use crate::routes::{folders::list_owned_folders, router, NativeRoutes};
use serde_json::{Map, Value};
use std::{io, path::Path};
use tofu_channels_router::channels::attachments::{classify, size_below_bytes};
use tofu_resource_fabric::migration::{FileAccess, ScopedFilesystem};

const UNAVAILABLE: &str = "attachment_unavailable";
const UNKNOWN_PROJECT: &str = "attachment_project_unknown";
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
    let roots = source
        .get("roots")
        .and_then(Value::as_array)
        .ok_or(UNAVAILABLE)?;
    if !matches!(roots.as_slice(), [root] if root.as_str() == Some(project)) {
        return Err(UNAVAILABLE);
    }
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
    if registration(routes, owner, project).await?.as_ref() != Some(&authorized) {
        return Err(UNKNOWN_PROJECT);
    }
    if record.get("sha256").and_then(Value::as_str) != Some(digest.as_str())
        || record.get("size").and_then(Value::as_u64) != Some(bytes.len() as u64)
    {
        return Err(CHANGED);
    }
    Ok((bytes, mime))
}
