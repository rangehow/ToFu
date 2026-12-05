//! Owner-scoped shared file listing, cursor validation and live metadata observations.

use super::*;
use tofu_contracts::project_dispatch::{segmented_ready, DispatchDocument};
use tofu_project::deep_retire_part4::{
    pd_repo_check_conversation, pd_sf_check_candidate_workspace,
};
use tofu_project::dispatch_core::canonical_compact_json;
use tofu_project::dispatch_repo_core::repo_evidence_owner_matches;
use tofu_project::dispatch_repo_ext::{seg_key, sf_check_record, sf_next_cursor, sf_parse_cursor};
use tofu_project::error::ProjectError;

// Project shared-files page bounds from contracts/project_shared_files_v1.schema.json.
const PAGE_ENTRIES: usize = 16;
const MAX_PAGE_BYTES: usize = 65_536;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let tenant = json!(principal.and_then(|principal| principal.tenant_id.as_deref()));
    match list(routes, query, owner, &tenant).await {
        Ok(page) => v4_conditional_read_response(method, headers, &page, request_id),
        Err(error) => project_error_response(method, path, request_id, error),
    }
}

fn bad_request(message: &str) -> ProjectRouteError {
    ProjectRouteError::BadRequest(message.to_owned())
}

fn invalid_record() -> ProjectRouteError {
    bad_request("Invalid shared-file record")
}

fn project_error(error: ProjectError) -> ProjectRouteError {
    match error {
        ProjectError::Permission(_) => ProjectRouteError::Forbidden,
        _ => bad_request(&error.to_string()),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("internal shared-file storage payload is an object"),
    }
}

async fn list(
    routes: &NativeRoutes,
    query: Option<&str>,
    owner: i64,
    tenant: &Value,
) -> Result<Value, ProjectRouteError> {
    let query = parse_continuity_query(query, &["path", "cursor"], &["path"])
        .map_err(ProjectRouteError::BadRequest)?;
    let project = canonical_abs_project_path(&query["path"]).map_err(bad_request)?;
    let key = dispatch_project_key(owner, &project);
    let row = routes
        .query(
            "record.get",
            object(json!({"namespace":SHARED_FILES_NAMESPACE,"key":key,"user_id":owner})),
        )
        .await?;
    let (revision, entries) = if row.is_null() {
        (0, Vec::new())
    } else {
        let revision = positive(&row["version"]).ok_or_else(invalid_record)?;
        let value = &row["value"];
        if !exact_fields(value, &["owner", "projectPath", "tenant", "entries"]) {
            return Err(invalid_record());
        }
        sf_check_record(
            value,
            owner,
            &project,
            tenant,
            SHARED_FILES_MAX_RECORD_BYTES,
            SHARED_FILES_MAX_PATH_BYTES,
        )
        .map_err(project_error)?;
        let entries = value["entries"]
            .as_array()
            .filter(|entries| entries.len() <= SHARED_FILES_MAX_ENTRIES)
            .ok_or_else(invalid_record)?;
        let entries = entries
            .iter()
            .map(StoredEntry::parse)
            .collect::<Result<Vec<_>, _>>()?;
        (revision, entries)
    };
    let start = sf_parse_cursor(
        &json!(query.get("cursor")),
        &key,
        tenant,
        revision,
        entries.len(),
    )
    .map_err(project_error)?;
    let end = (start + PAGE_ENTRIES).min(entries.len());
    let next_cursor = sf_next_cursor(&key, tenant, revision, end, entries.len());
    let mut page = Vec::with_capacity(end - start);
    let mut checked_human_sources = std::collections::HashSet::new();
    for entry in entries.into_iter().skip(start).take(end - start) {
        match &entry.source {
            SharedSource::Human(identity) => {
                if entry.root != project {
                    return Err(ProjectRouteError::Forbidden);
                }
                if checked_human_sources.insert(identity.clone()) {
                    let (conversation, turn, revision) = identity;
                    verify_plain_human_source(
                        routes,
                        owner,
                        &project,
                        conversation,
                        turn,
                        *revision,
                    )
                    .await?;
                }
            }
            SharedSource::Candidate { assignment, task } => {
                verify_candidate(
                    routes,
                    owner,
                    &project,
                    tenant,
                    assignment,
                    task,
                    &entry.root,
                )
                .await?;
            }
        }
        page.push(entry);
    }
    let observations = tokio::task::spawn_blocking(move || {
        page.into_iter()
            .map(StoredEntry::observe)
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| bad_request("Shared-file observations unavailable"))?;
    let page = json!({
        "projectPath":project,"revision":revision,"entries":observations,"nextCursor":next_cursor,
    });
    if canonical_compact_json(&page).len() > MAX_PAGE_BYTES {
        return Err(bad_request("Shared-file page byte capacity exceeded"));
    }
    Ok(page)
}

fn exact_fields(value: &Value, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
    })
}

fn positive(value: &Value) -> Option<i64> {
    value.as_i64().filter(|value| *value > 0)
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(is_lower_hex_64)
}

fn identifier(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && text.chars().count() <= 256)
}

enum SharedSource {
    Human((String, String, i64)),
    Candidate { assignment: String, task: String },
}

struct StoredEntry {
    source: SharedSource,
    root: String,
    identity: [u64; 2],
    public: Value,
}

impl StoredEntry {
    fn parse(stored: &Value) -> Result<Self, ProjectRouteError> {
        const STORED_FIELDS: &[&str] = &[
            "entry",
            "root",
            "rootIdentity",
            "commandId",
            "requestDigest",
            "tenant",
        ];
        const ENTRY_FIELDS: &[&str] = &[
            "id",
            "revision",
            "path",
            "purpose",
            "digest",
            "byteLength",
            "source",
            "checkpointSha",
            "knowledgeState",
            "status",
            "observedDigest",
            "replacementPath",
            "updatedAt",
        ];
        const SOURCE_FIELDS: &[&str] = &[
            "kind",
            "subject",
            "authorizationSource",
            "assignmentId",
            "grantRevision",
            "taskId",
        ];

        let entry = &stored["entry"];
        let source = &entry["source"];
        let root = stored["root"].as_str().ok_or_else(invalid_record)?;
        let identity: [u64; 2] =
            serde_json::from_value(stored["rootIdentity"].clone()).map_err(|_| invalid_record())?;
        if !exact_fields(stored, STORED_FIELDS)
            || !exact_fields(entry, ENTRY_FIELDS)
            || !exact_fields(source, SOURCE_FIELDS)
            || !identifier(&stored["commandId"])
            || !digest(&stored["requestDigest"])
            || !identifier(&entry["id"])
            || positive(&entry["revision"]).is_none()
            || !entry["purpose"].as_str().is_some_and(|text| {
                !text.is_empty() && text.len() <= SHARED_FILES_MAX_PURPOSE_BYTES
            })
            || !digest(&entry["digest"])
            || !entry["byteLength"]
                .as_u64()
                .is_some_and(|size| size <= SHARED_FILES_MAX_CONTENT_BYTES as u64)
            || !identifier(&source["subject"])
            || !(entry["checkpointSha"].is_null()
                || entry["checkpointSha"].as_str().is_some_and(|value| {
                    matches!(value.len(), 40 | 64)
                        && value
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                }))
            || !matches!(
                entry["knowledgeState"].as_str(),
                Some("candidate" | "adopted")
            )
            || !matches!(
                entry["status"].as_str(),
                Some("current" | "changed" | "missing" | "unsafe" | "unavailable" | "oversized")
            )
            || !(entry["observedDigest"].is_null() || digest(&entry["observedDigest"]))
            || !entry["updatedAt"]
                .as_f64()
                .is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0)
        {
            return Err(invalid_record());
        }
        let grant_witness = || {
            let assignment = source["assignmentId"]
                .as_str()
                .filter(|id| !id.is_empty())?;
            let task = source["taskId"].as_str().filter(|id| !id.is_empty())?;
            positive(&source["grantRevision"])?;
            (assignment.chars().count() <= 256 && task.chars().count() <= 256)
                .then_some((assignment, task))
        };
        let source = match source["kind"].as_str() {
            Some("human")
                if grant_witness().is_some()
                    || ["assignmentId", "grantRevision", "taskId"]
                        .iter()
                        .all(|field| source[field].is_null()) =>
            {
                SharedSource::Human(
                    validate_auth_source(source.get("authorizationSource")).map_err(bad_request)?,
                )
            }
            Some("files_grant")
                if source["authorizationSource"].is_null()
                    && entry["knowledgeState"] == "candidate" =>
            {
                let (assignment, task) = grant_witness().ok_or_else(invalid_record)?;
                SharedSource::Candidate {
                    assignment: assignment.to_owned(),
                    task: task.to_owned(),
                }
            }
            _ => return Err(invalid_record()),
        };
        Ok(Self {
            source,
            root: canonical_abs_project_path(root).map_err(bad_request)?,
            identity,
            public: entry.clone(),
        })
    }

    fn observe(mut self) -> Value {
        let relative = self.public["path"]
            .as_str()
            .expect("validated shared-file path");
        match observe_digest(&self.root, self.identity, relative) {
            Ok(observed) => {
                let status = if self.public["digest"] == observed {
                    "current"
                } else {
                    "changed"
                };
                self.public["status"] = json!(status);
                self.public["observedDigest"] = json!(observed);
            }
            Err(status) => {
                self.public["status"] = json!(status);
                self.public["observedDigest"] = Value::Null;
            }
        }
        self.public
    }
}

async fn verify_candidate(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    tenant: &Value,
    assignment: &str,
    task: &str,
    root: &str,
) -> Result<(), ProjectRouteError> {
    let read_document = |collection: &str, id: &str| {
        routes.query(
            "project.dispatch.get",
            object(json!({
                "user_id":owner,"project_path":project,"collection":collection,"id":id,
            })),
        )
    };
    let segmented = seg_key(assignment);
    let (direct, segment) = tokio::try_join!(
        read_document("assignments", assignment),
        read_document("assignments", &segmented),
    )?;
    let document = DispatchDocument::resolve_envelopes(assignment, &segmented, direct, segment)
        .ok()
        .flatten()
        .ok_or(ProjectRouteError::Forbidden)?;
    if document.is_segmented() && !segmented_ready(&read_document("head", "root").await?["value"]) {
        return Err(ProjectRouteError::Forbidden);
    }
    let record = document.record();
    if record["grant"]["owner"] != owner
        || record["grant"].get("tenant") != Some(tenant)
        || record["request"]["projectPath"] != project
    {
        return Err(ProjectRouteError::Forbidden);
    }
    let recipient = record["request"]["recipientId"]
        .as_str()
        .filter(|id| is_valid_continuity_id(id))
        .ok_or(ProjectRouteError::Forbidden)?;
    let (conversation, workspace) = tokio::try_join!(
        routes.query(
            "conversation.get",
            object(json!({
                "user_id":owner,"conv_id":recipient,"derive_messages":false,
            }))
        ),
        routes.query(
            "integration.workspace.get",
            object(json!({
                "user_id":owner,"project_root":project,"task_id":task,
            }))
        ),
    )?;
    let metadata = conversation.get("metadata").unwrap_or(&conversation);
    let canonical_project = normalize_project_path(
        metadata["settings"]["projectPath"]
            .as_str()
            .unwrap_or_default(),
    );
    pd_repo_check_conversation(
        metadata,
        &canonical_project,
        project,
        repo_evidence_owner_matches(metadata, owner),
    )
    .map_err(|_| ProjectRouteError::Forbidden)?;
    pd_sf_check_candidate_workspace(&workspace, owner, project, task, root).map_err(project_error)
}

/// Read bounded regular-file bytes under the registered root descriptor.
#[cfg(unix)]
fn observe_digest(root: &str, identity: [u64; 2], relative: &str) -> Result<String, &'static str> {
    use rustix::fs::{fstat, openat, statat, AtFlags, FileType, Mode, OFlags};
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::unix::fs::MetadataExt;

    fn classify(error: io::Error) -> &'static str {
        match error.raw_os_error() {
            Some(code) if code == rustix::io::Errno::NOENT.raw_os_error() => "missing",
            Some(code)
                if code == rustix::io::Errno::LOOP.raw_os_error()
                    || code == rustix::io::Errno::NOTDIR.raw_os_error() =>
            {
                "unsafe"
            }
            _ => "unavailable",
        }
    }

    let mut directory =
        tofu_resource_fabric::migration::open_workspace_directory(Path::new(root), "")
            .map_err(classify)?;
    let root = fstat(&directory).map_err(|error| classify(error.into()))?;
    if [u128::from(root.st_dev), u128::from(root.st_ino)] != identity.map(u128::from) {
        return Err("unsafe");
    }
    let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
    for segment in parent.split('/').filter(|segment| !segment.is_empty()) {
        directory = openat(
            &directory,
            segment,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| classify(error.into()))?;
    }
    let current = || {
        statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| classify(error.into()))
    };
    let present = current()?;
    if FileType::from_raw_mode(present.st_mode) != FileType::RegularFile || present.st_nlink != 1 {
        return Err("unsafe");
    }
    let mut file = File::from(
        openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| classify(error.into()))?,
    );
    let before = file.metadata().map_err(classify)?;
    if !before.is_file() || before.nlink() != 1 {
        return Err("unsafe");
    }
    if u128::from(before.dev()) != u128::from(present.st_dev)
        || u128::from(before.ino()) != u128::from(present.st_ino)
    {
        return Err("unavailable");
    }
    let limit = SHARED_FILES_MAX_CONTENT_BYTES as u64;
    if before.len() > limit {
        return Err("oversized");
    }
    let mut content = Vec::with_capacity(before.len() as usize);
    (&mut file)
        .take(limit + 1)
        .read_to_end(&mut content)
        .map_err(classify)?;
    if content.len() as u64 > limit {
        return Err("oversized");
    }
    let after = file.metadata().map_err(classify)?;
    let present = current()?;
    if after.nlink() != 1
        || before.len() != content.len() as u64
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || u128::from(after.dev()) != u128::from(present.st_dev)
        || u128::from(after.ino()) != u128::from(present.st_ino)
    {
        return Err("unavailable");
    }
    std::str::from_utf8(&content).map_err(|_| "unsafe")?;
    Ok(sha256_hex(&content))
}

#[cfg(not(unix))]
fn observe_digest(
    _root: &str,
    _identity: [u64; 2],
    _relative: &str,
) -> Result<String, &'static str> {
    Err("unsafe")
}
