//! Owned assignment history and exact lookups over the dispatch storage contract.

use super::*;
use std::collections::BTreeSet;
use tofu_contracts::project_dispatch::{
    CUTOVER_FORMAT, HISTORY_PAGE_ROWS as PAGE_ROWS, LEGACY_NAMESPACE, STORAGE_FORMAT,
};
use tofu_project::dispatch_core::pd_hist_legacy_page;
use tofu_project::dispatch_core::{hist_page_cursors, hist_parse_cursor};
use tofu_project::dispatch_repo_core::{
    repo_batch_assignment_id, repo_batch_identity, repo_batch_requests_derive,
    repo_command_identity,
};
use tofu_project::dispatch_repo_ext::seg_validate_head;

const ORDER_INDEX: &str = "assignments:order:";
const CONTENT_PREVIEW_CHARS: usize = 2_000;

pub(super) fn integrity(detail: &str) -> Error {
    RouteStorageError::new("database_integrity", detail, false, None, None).into()
}

impl Dispatch<'_> {
    async fn history_head(&self) -> Result<bool, Error> {
        let head = match self.document("head", "root").await {
            Ok(head) => head,
            Err(Error::Missing) => return Ok(false),
            Err(error) => return Err(error),
        };
        let state = &head["value"]["state"];
        // Other project services can own parts of the same head before assignment
        // history has entered cutover. The format identifies a history snapshot.
        if state
            .as_object()
            .is_some_and(|state| !state.contains_key("format"))
        {
            return Ok(false);
        }
        seg_validate_head(
            &head,
            self.principal.owner,
            &self.project,
            STORAGE_FORMAT,
            CUTOVER_FORMAT,
        )
        .map_err(|_| integrity("Invalid project dispatch history head"))?;
        Ok(matches!(state["phase"].as_str(), Some("copied" | "ready")))
    }

    async fn legacy_snapshot(&self) -> Result<Value, Error> {
        let mut document = self.record(LEGACY_NAMESPACE, &self.project).await?;
        if document["format"] == CUTOVER_FORMAT {
            Ok(document["original"].take())
        } else {
            Ok(document)
        }
    }

    async fn legacy_history(&self) -> Result<Vec<Value>, Error> {
        let mut snapshot = self.legacy_snapshot().await?;
        if snapshot.is_null() {
            return Ok(Vec::new());
        }
        let Some(Value::Array(assignments)) = snapshot
            .as_object_mut()
            .and_then(|snapshot| snapshot.remove("assignments"))
        else {
            return Err(integrity("Invalid legacy project dispatch history"));
        };
        Ok(assignments)
    }

    async fn history_view(&self, row: &Value, preview: bool) -> Result<Value, Error> {
        let projection = if preview {
            ExecutionProjection::Preview(CONTENT_PREVIEW_CHARS)
        } else {
            ExecutionProjection::Full
        };
        let execution = match self.read_execution(row, false, projection).await? {
            Some((attempt, turn)) => {
                let mut execution = execution_view(&attempt, &turn);
                if preview {
                    execution["result"] = match turn["contentPreview"].as_str() {
                        Some(text) => json!({"content":text}),
                        None => json!({}),
                    };
                }
                execution
            }
            None => Value::Null,
        };
        Ok(svc_build_view(
            row,
            &execution,
            &Value::Null,
            None,
            None,
            preview,
            false,
        ))
    }

    async fn exact_document(
        &self,
        collection: &str,
        id: &str,
        legacy: Option<&Value>,
    ) -> Result<Option<Value>, Error> {
        match self.dispatch_document(collection, id).await? {
            Some(document) if legacy.is_none() || !document.is_segmented() => {
                Ok(Some(document.into_record()))
            }
            _ => Ok(legacy
                .and_then(|snapshot| snapshot[collection].as_array())
                .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())),
        }
    }

    fn visible(&self, row: &Value) -> bool {
        row["request"]["projectPath"] == self.project && self.require_owner(row).is_ok()
    }

    async fn exact_history(
        &self,
        assignment_id: Option<&str>,
        command_id: Option<&str>,
        project_key: &str,
    ) -> Result<Value, Error> {
        let id = if let Some(command_id) = command_id {
            repo_command_identity(LEGACY_NAMESPACE, project_key, command_id)
                .map_err(|_| Error::InvalidHistory)?
        } else {
            identity(&json!(assignment_id))
                .map_err(|_| Error::InvalidHistory)?
                .to_owned()
        };
        let legacy = self.legacy_lookup_snapshot().await?;
        let row = self
            .exact_document("assignments", &id, legacy.as_ref())
            .await?;
        let rows = match row.filter(|row| self.visible(row)) {
            Some(row) => vec![self.history_view(&row, false).await?],
            None if assignment_id.is_some() => return Err(Error::Missing),
            None => Vec::new(),
        };
        Ok(json!({"assignments":rows,"olderCursor":null,"newerCursor":null}))
    }

    async fn legacy_lookup_snapshot(&self) -> Result<Option<Value>, Error> {
        if self.history_head().await? {
            return Ok(None);
        }
        let snapshot = self.legacy_snapshot().await?;
        if snapshot.is_null() && self.history_head().await? {
            return Ok(None);
        }
        Ok(Some(snapshot))
    }

    async fn batch_receipt(&self, command: &str) -> Result<Value, Error> {
        let key = self.history_key();
        let id = repo_batch_identity(LEGACY_NAMESPACE, &key, command)
            .map_err(|_| Error::InvalidHistory)?;
        let legacy = self.legacy_lookup_snapshot().await?;
        let empty = || json!({"batch":null});
        let Some(batch) = self.exact_document("batches", &id, legacy.as_ref()).await? else {
            return Ok(empty());
        };
        let request = &batch["request"];
        if request["projectPath"] != self.project {
            return Err(integrity("Batch receipt escaped its project"));
        }
        let expected = repo_batch_requests_derive(request)
            .map_err(|_| integrity("Invalid batch receipt request"))?;
        let members = batch["assignmentIds"]
            .as_array()
            .filter(|ids| ids.len() == expected.len())
            .ok_or_else(|| integrity("Invalid batch receipt members"))?;
        let mut rows = Vec::with_capacity(expected.len());
        for (ordinal, (member, request)) in members.iter().zip(expected).enumerate() {
            let expected_id = repo_batch_assignment_id(&id, ordinal)
                .map_err(|_| integrity("Invalid batch receipt member identity"))?;
            if member != &expected_id {
                return Err(integrity("Batch receipt member changed"));
            }
            let row = self
                .exact_document("assignments", &expected_id, legacy.as_ref())
                .await?
                .ok_or_else(|| integrity("Batch receipt lost an assignment"))?;
            if !self.visible(&row) {
                return Ok(empty());
            }
            if row["request"] != request {
                return Err(integrity(
                    "Batch receipt lost its frozen assignment request",
                ));
            }
            rows.push(row);
        }
        let mut assignments = Vec::with_capacity(rows.len());
        for row in rows {
            assignments.push(self.history_view(&row, false).await?);
        }
        Ok(json!({"batch":{"batchId":id,"request":request,"assignments":assignments}}))
    }

    pub(super) fn history_key(&self) -> String {
        format!(
            "{}:{:x}",
            self.principal.owner,
            Sha256::digest(self.project.as_bytes())
        )
    }

    async fn history_rows(
        &self,
        cursor: Option<&str>,
        project_key: &str,
    ) -> Result<(Vec<Value>, Value), Error> {
        let prefix = format!("{project_key}:indexes:{ORDER_INDEX}");
        let parsed =
            hist_parse_cursor(&json!(cursor), &prefix).map_err(|_| Error::InvalidHistory)?;
        let after = parsed["after"].as_str().unwrap_or_default();
        let reverse = parsed["reverse"] == true;
        let legacy = if self.history_head().await? {
            None
        } else {
            let snapshot = self.legacy_history().await?;
            // The frozen legacy snapshot can be removed when cutover publishes.
            if snapshot.is_empty() && self.history_head().await? {
                None
            } else {
                Some(snapshot)
            }
        };
        let mut selected = Vec::new();
        let has_more = if let Some(snapshot) = legacy {
            let page = pd_hist_legacy_page(&snapshot, &prefix, after, reverse, PAGE_ROWS);
            let has_more = page.len() > PAGE_ROWS;
            for entry in page.into_iter().take(PAGE_ROWS) {
                let key = entry["key"].as_str().unwrap_or_default().to_owned();
                if let Value::Object(mut entry) = entry {
                    selected.push((key, entry.remove("row").unwrap_or_default()));
                }
            }
            has_more
        } else {
            let list = self.routes.query("project.dispatch.list", object(json!({
                "user_id":self.principal.owner,"project_path":self.project,"collection":"indexes",
                "prefix":ORDER_INDEX,"after_key":after,"reverse":reverse,"limit":PAGE_ROWS+1,
            }))).await?;
            let page = list
                .as_array()
                .filter(|page| page.len() <= PAGE_ROWS + 1)
                .ok_or_else(|| integrity("Invalid dispatch assignment index page"))?;
            let mut previous = after;
            for entry in page.iter().take(PAGE_ROWS) {
                let key = entry["key"].as_str().unwrap_or_default();
                let index = &entry["value"];
                let id = index["id"].as_str().filter(|id| !id.is_empty());
                let sequence = index["sequence"].as_u64().filter(|n| *n > 0);
                let (Some(id), Some(sequence)) = (id, sequence) else {
                    return Err(integrity("Invalid dispatch assignment index entry"));
                };
                let in_order = previous.is_empty()
                    || if reverse {
                        key < previous
                    } else {
                        key > previous
                    };
                if !in_order || key != format!("{prefix}{sequence:020}") {
                    return Err(integrity("Invalid dispatch assignment index order"));
                }
                previous = key;
                let document = self
                    .dispatch_document("assignments", id)
                    .await?
                    .filter(|document| document.sequence() == Some(sequence))
                    .ok_or_else(|| integrity("Dispatch history index lost assignment evidence"))?;
                selected.push((key.to_owned(), document.into_record()));
            }
            page.len() > PAGE_ROWS
        };
        if !reverse {
            selected.reverse();
        }
        let mut keys = Vec::with_capacity(selected.len());
        let mut rows = Vec::with_capacity(selected.len());
        for (key, row) in selected {
            keys.push(key);
            if self.visible(&row) {
                rows.push(row);
            }
        }
        let cursors = hist_page_cursors(&keys, reverse, after, has_more);
        Ok((rows, cursors))
    }

    async fn history_page(&self, cursor: Option<&str>, project_key: &str) -> Result<Value, Error> {
        let (records, cursors) = self.history_rows(cursor, project_key).await?;
        let mut rows = Vec::with_capacity(records.len());
        for row in records {
            rows.push(self.history_view(&row, true).await?);
        }
        Ok(
            json!({"assignments":rows,"olderCursor":cursors["olderCursor"],"newerCursor":cursors["newerCursor"]}),
        )
    }
}

pub(in crate::routes) async fn read_router_worker_summary(
    routes: &NativeRoutes,
    auth: &AuthContext,
    binding: &crate::routes::router::CoordinationBinding,
) -> Result<Map<String, Value>, RouteStorageError> {
    use tofu_project::dispatch_continuation_delegation::cont_worker_phase;

    let result = async {
        let input = object(json!({"projectPath":binding.project_path}));
        let dispatch = context(routes, auth, &input)?;
        let (assignments, cursors) = dispatch.history_rows(None, &dispatch.history_key()).await?;
        let mut active_workers = 0;
        let mut active_requests = BTreeSet::new();
        for assignment in &assignments {
            let request = &assignment["request"];
            if request["coordinatorId"].as_str() != Some(binding.conversation_id.as_str())
                || assignment["grant"]["bindingRevision"].as_i64() != Some(binding.revision)
                || request["profile"]["mode"] == "coordinator"
                || assignment["grant"]["revoked"] != false
            {
                continue;
            }
            let execution = dispatch
                .read_execution(assignment, false, ExecutionProjection::Metadata)
                .await?;
            let status = match execution {
                Some((attempt, turn)) => cont_execution_status(&attempt, &turn, "lead_hold"),
                None => "queued".to_owned(),
            };
            if matches!(
                cont_worker_phase(&json!({"status":status})),
                "running" | "on_hold"
            ) {
                let source = request["authorizationSource"]["turnId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| integrity("Active Worker request has no source Turn"))?;
                active_workers += 1;
                active_requests.insert(source);
            }
        }
        let coverage = if cursors["olderCursor"].is_null() {
            "complete"
        } else {
            "newest_page"
        };
        Ok(object(json!({
            "activeWorkers":active_workers,
            "activeRequests":active_requests.len(),
            "workersCoverage":coverage,
        })))
    }
    .await;
    result.map_err(|error| match error {
        Error::Storage(error) => error,
        _ => RouteStorageError::new(
            "database_integrity",
            "Invalid Coordinator Worker history",
            false,
            None,
            None,
        ),
    })
}

/// If `raw_path` is a linked Git worktree (`.git` file pointing to
/// `<repo>/.git/worktrees/<name>`), resolve `<repo>` so coordination history
/// queries using a worker worktree path find the owning project's assignments.
fn resolve_worktree_parent_repo(raw_path: &str) -> Option<String> {
    let dot_git = std::path::Path::new(raw_path).join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let content = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = content
        .lines()
        .next()?
        .trim()
        .strip_prefix("gitdir:")?
        .trim();
    if gitdir_raw.is_empty() {
        return None;
    }
    let gitdir_path = {
        let p = std::path::Path::new(gitdir_raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::path::Path::new(raw_path).join(p)
        }
    };
    // `<repo>/.git/worktrees/<name>` -> parent (`worktrees`) -> parent (`.git`) -> parent (`<repo>`)
    let parent_worktrees = gitdir_path.parent()?;
    if parent_worktrees.file_name().and_then(|n| n.to_str()) != Some("worktrees") {
        return None;
    }
    let repo_git = parent_worktrees.parent()?;
    let repo_root = repo_git.parent()?;
    let canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let resolved = canon.to_string_lossy().into_owned();
    (resolved != raw_path).then_some(resolved)
}

pub(in crate::routes) async fn read_assignment_history(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    query: &HashMap<String, String>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let raw_project = query.get("path").map(String::as_str).unwrap_or("");
        let dispatch = context(routes, auth, &object(json!({"projectPath": raw_project})))?;
        let repo_key = dispatch.history_key();
        let assignment = query.get("assignmentId").map(String::as_str);
        let command = query.get("commandId").map(String::as_str);
        let cursor = query.get("cursor").map(String::as_str);
        let primary = if assignment.is_some() || command.is_some() {
            dispatch.exact_history(assignment, command, &repo_key).await
        } else {
            dispatch.history_page(cursor, &repo_key).await
        };
        let should_try_parent = match &primary {
            Ok(data) => data
                .get("assignments")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty),
            Err(Error::Missing) => true,
            Err(_) => false,
        };
        if should_try_parent {
            if let Some(parent_repo) = resolve_worktree_parent_repo(&dispatch.project) {
                if let Ok(parent_dispatch) =
                    context(routes, auth, &object(json!({"projectPath": parent_repo})))
                {
                    let parent_key = parent_dispatch.history_key();
                    let fallback = if assignment.is_some() || command.is_some() {
                        parent_dispatch
                            .exact_history(assignment, command, &parent_key)
                            .await
                    } else {
                        parent_dispatch.history_page(cursor, &parent_key).await
                    };
                    if let Ok(parent_data) = fallback {
                        let non_empty = parent_data
                            .get("assignments")
                            .and_then(Value::as_array)
                            .is_none_or(|items| !items.is_empty());
                        if non_empty {
                            return Ok(parent_data);
                        }
                    }
                }
            }
        }
        primary
    }
    .await;
    match result {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(Error::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(error) => error.problem(method, path, request_id),
    }
}

pub(in crate::routes) async fn read_batch_receipt(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    query: &HashMap<String, String>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let raw_project = query.get("path").map(String::as_str).unwrap_or("");
        let command_id = query
            .get("commandId")
            .map(String::as_str)
            .ok_or(Error::InvalidInput)?;
        let context = context(routes, auth, &object(json!({"projectPath": raw_project})))?;
        context.batch_receipt(command_id).await
    }
    .await;
    match result {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(Error::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(error) => error.problem(method, path, request_id),
    }
}
