//! Owned assignment history and exact lookups over the dispatch storage contract.

use super::*;
use tofu_project::deep_retire_core::pd_hist_legacy_page;
use tofu_project::dispatch_core::{hist_page_cursors, hist_parse_cursor};
use tofu_project::dispatch_repo_core::repo_command_identity;
use tofu_project::dispatch_repo_ext::{seg_key, seg_validate_head};

const LEGACY_NAMESPACE: &str = "project.dispatch.v1";
const STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
const CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
const ORDER_INDEX: &str = "assignments:order:";
// historyPage.assignments.maxItems in contracts/project_dispatch_v1.schema.json.
const PAGE_ROWS: usize = 32;
const CONTENT_PREVIEW_CHARS: usize = 2_000;

fn integrity(detail: &str) -> Error {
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

    async fn legacy_history(&self) -> Result<Vec<Value>, Error> {
        let document = self.record(LEGACY_NAMESPACE, &self.project).await?;
        if document.is_null() {
            return Ok(Vec::new());
        }
        let snapshot = if document["format"] == CUTOVER_FORMAT {
            &document["original"]
        } else {
            &document
        };
        snapshot["assignments"]
            .as_array()
            .cloned()
            .ok_or_else(|| integrity("Invalid legacy project dispatch history"))
    }

    async fn history_view(&self, row: &Value, preview: bool) -> Result<Value, Error> {
        let execution = match self
            .read_execution(row, false, preview.then_some(CONTENT_PREVIEW_CHARS))
            .await?
        {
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

    async fn history_document(&self, id: &str) -> Result<Option<Value>, Error> {
        match self.document("assignments", &seg_key(id)).await {
            Ok(document) => {
                let value = &document["value"];
                if value["record"]["id"] != id || value["sequence"].as_u64().is_none_or(|n| n == 0)
                {
                    return Err(integrity("Invalid segmented assignment evidence"));
                }
                Ok(Some(value.clone()))
            }
            Err(Error::Missing) => match self.document("assignments", id).await {
                Ok(document) if document["value"]["id"] == id => {
                    Ok(Some(document["value"].clone()))
                }
                Ok(_) => Err(integrity("Invalid native assignment evidence")),
                Err(Error::Missing) => Ok(None),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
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
        let indexed = self.history_head().await?;
        let row = match self.history_document(&id).await? {
            Some(value) if indexed => Some(value.get("record").unwrap_or(&value).clone()),
            Some(value) if value.get("record").is_none() => Some(value),
            _ if !indexed => self
                .legacy_history()
                .await?
                .into_iter()
                .find(|row| row["id"] == id),
            _ => None,
        };
        let rows = match row.filter(|row| self.visible(row)) {
            Some(row) => vec![self.history_view(&row, false).await?],
            None if assignment_id.is_some() => return Err(Error::Missing),
            None => Vec::new(),
        };
        Ok(json!({"assignments":rows,"olderCursor":null,"newerCursor":null}))
    }

    async fn history_page(&self, cursor: Option<&str>, project_key: &str) -> Result<Value, Error> {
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
                let mut value = self
                    .history_document(id)
                    .await?
                    .filter(|value| value["sequence"] == sequence)
                    .ok_or_else(|| integrity("Dispatch history index lost assignment evidence"))?;
                let row = value
                    .as_object_mut()
                    .and_then(|value| value.remove("record"))
                    .unwrap_or(value);
                selected.push((key.to_owned(), row));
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
                rows.push(self.history_view(&row, true).await?);
            }
        }
        let cursors = hist_page_cursors(&keys, reverse, after, has_more);
        Ok(
            json!({"assignments":rows,"olderCursor":cursors["olderCursor"],"newerCursor":cursors["newerCursor"]}),
        )
    }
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
        let context = context(routes, auth, &object(json!({"projectPath":query["path"]})))?;
        let repo_key = format!(
            "{}:{:x}",
            context.principal.owner,
            Sha256::digest(context.project.as_bytes())
        );
        let assignment = query.get("assignmentId").map(String::as_str);
        let command = query.get("commandId").map(String::as_str);
        if assignment.is_some() || command.is_some() {
            context.exact_history(assignment, command, &repo_key).await
        } else {
            context
                .history_page(query.get("cursor").map(String::as_str), &repo_key)
                .await
        }
    }
    .await;
    match result {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(Error::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(error) => error.problem(method, path, request_id),
    }
}
