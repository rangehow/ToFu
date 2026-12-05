//! Read owned scope changes and mailbox evidence through the dispatch authority.

use super::*;
use tofu_contracts::project_dispatch::{CUTOVER_FORMAT, STORAGE_FORMAT};
use tofu_project::deep_retire_part3::pd_sc_build_view;
use tofu_project::dispatch_changes_budget::sc_command_identity;
use tofu_project::dispatch_repo_ext::{seg_key, seg_validate_head};

// contracts/project_scope_change_v1.schema.json / limits.changesPerProject and $defs.id.
const MAX_CHANGES: usize = 128;
const MAX_ID: usize = 256;
const ORDER: &str = "scope_changes:order:";

fn params(value: Value) -> Map<String, Value> {
    let Value::Object(params) = value else {
        unreachable!("scope query object")
    };
    params
}

fn invalid(detail: &str) -> RouteStorageError {
    RouteStorageError::new("database_integrity", detail, false, None, None)
}

async fn head(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Value, RouteStorageError> {
    let envelope = match routes
        .query(
            "project.dispatch.get",
            params(json!({
                "user_id":owner,"project_path":project,"collection":"head","id":"root",
            })),
        )
        .await
    {
        Ok(envelope) => envelope,
        Err(error)
            if matches!(
                error.code.as_str(),
                "unknown_operation" | "database_unsupported"
            ) =>
        {
            return Ok(Value::Null);
        }
        Err(error) => return Err(error),
    };
    let state = &envelope["value"]["state"];
    if state.get("format").is_none() {
        return Ok(Value::Null);
    }
    seg_validate_head(&envelope, owner, project, STORAGE_FORMAT, CUTOVER_FORMAT)
        .map_err(|_| invalid("Invalid dispatch scope history head"))?;
    Ok(envelope)
}

async fn document(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    id: &str,
    sequence: Option<u64>,
) -> Result<Option<Value>, RouteStorageError> {
    let envelope = routes.query("project.dispatch.get", params(json!({
        "user_id":owner,"project_path":project,"collection":"scope_changes","id":seg_key(id),
    }))).await?;
    if envelope.is_null() {
        return Ok(None);
    }
    let stored = &envelope["value"];
    let Some(actual) = stored["sequence"].as_u64().filter(|sequence| *sequence > 0) else {
        return Err(invalid("Invalid dispatch scope document sequence"));
    };
    if stored["record"]["changeId"] != id || sequence.is_some_and(|expect| expect != actual) {
        return Err(invalid("Dispatch scope history index changed"));
    }
    Ok(Some(stored["record"].clone()))
}

async fn segmented(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    key: &str,
    snapshot: &Value,
    id: Option<&str>,
) -> Result<Vec<Value>, RouteStorageError> {
    if let Some(id) = id {
        return Ok(document(routes, owner, project, id, None)
            .await?
            .into_iter()
            .collect());
    }
    let length = snapshot["value"]["state"]["counts"]["scopeChanges"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= MAX_CHANGES)
        .ok_or_else(|| invalid("Invalid dispatch scope history count"))?;
    let prefix = format!("{key}:indexes:{ORDER}");
    let mut rows = Vec::with_capacity(length);
    let mut after = String::new();
    let mut ids = HashSet::new();
    while rows.len() < length {
        let page = routes.query("project.dispatch.list", params(json!({
            "user_id":owner,"project_path":project,"collection":"indexes","prefix":ORDER,"after_key":after,
        }))).await?;
        let page = page
            .as_array()
            .filter(|page| !page.is_empty() && rows.len() + page.len() <= length)
            .ok_or_else(|| invalid("Incomplete or excess dispatch scope history"))?;
        for index in page {
            let record = &index["value"];
            let sequence = record["sequence"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("Invalid dispatch scope index sequence"))?;
            let id = record["id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= MAX_ID)
                .ok_or_else(|| invalid("Invalid dispatch scope index identity"))?;
            let next = format!("{prefix}{sequence:020}");
            if index["key"] != next || next <= after || !ids.insert(id.to_owned()) {
                return Err(invalid("Invalid dispatch scope index order"));
            }
            let row = document(routes, owner, project, id, Some(sequence))
                .await?
                .ok_or_else(|| invalid("Dispatch scope index lost its record"))?;
            rows.push(row);
            after = next;
        }
    }
    Ok(rows)
}

fn copied(head: &Value) -> bool {
    matches!(
        head["value"]["state"]["phase"].as_str(),
        Some("copied" | "ready")
    )
}

async fn rows(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    key: &str,
    command: Option<&str>,
) -> Result<Vec<Value>, ProjectRouteError> {
    let id = command
        .map(|command| sc_command_identity(key, &json!(command), MAX_ID))
        .transpose()
        .map_err(|_| {
            ProjectRouteError::BadRequest("Invalid scope change command identity".into())
        })?;
    let mut snapshot = head(routes, owner, project).await?;
    if !copied(&snapshot) {
        let legacy = routes
            .query(
                "record.get",
                params(json!({
                    "user_id":owner,"namespace":DISPATCH_LEGACY_NAMESPACE,"key":key,
                })),
            )
            .await?;
        let value = &legacy["value"];
        let original = if value["format"] == DISPATCH_CUTOVER_FORMAT {
            &value["original"]
        } else {
            value
        };
        if !original.is_null() {
            if original["binding"]["owner"] != owner
                || original["binding"]["projectPath"] != project
            {
                return Err(invalid("Legacy scope history escaped its project").into());
            }
            let changes = original
                .get("scopeChanges")
                .map(|value| {
                    value
                        .as_array()
                        .filter(|rows| rows.len() <= MAX_CHANGES)
                        .ok_or_else(|| invalid("Invalid legacy scope history"))
                })
                .transpose()?;
            return Ok(changes
                .into_iter()
                .flatten()
                .filter(|row| id.as_ref().is_none_or(|id| row["changeId"] == *id))
                .cloned()
                .collect());
        }
        // A compaction that won between the two reads already published the copy.
        snapshot = head(routes, owner, project).await?;
        if !copied(&snapshot) {
            if snapshot.is_null() && legacy.is_null() {
                return Ok(Vec::new());
            }
            return Err(invalid("Unpublished scope history lost its source").into());
        }
    }

    // A head revision witnesses the count and order when collecting multiple pages.
    // Point reads are independently atomic and have no order witness.
    let found = segmented(routes, owner, project, key, &snapshot, id.as_deref()).await;
    if id.is_none() && head(routes, owner, project).await?["version"] != snapshot["version"] {
        return Err(RouteStorageError::new(
            "database_conflict",
            "Project scope history changed during the read",
            true,
            None,
            None,
        )
        .into());
    }
    Ok(found?)
}

struct NotificationMailbox {
    key: String,
    binding: Value,
    head: MailboxHead,
    tail: Vec<Value>,
}

impl NotificationMailbox {
    async fn load(
        routes: &NativeRoutes,
        owner: i64,
        project: &str,
        recipient: &str,
    ) -> Option<Self> {
        let key = mailbox_key(owner, project, recipient);
        let binding = json!({"owner":owner,"project":project,"recipient":recipient});
        let head = read_mailbox_head(routes, &key, &binding).await.ok()?;
        let tail = read_mailbox_tail(routes, &key, &binding, &head)
            .await
            .ok()?;
        Some(Self {
            key,
            binding,
            head,
            tail,
        })
    }
}

async fn notification_evidence(
    routes: &NativeRoutes,
    mailbox: &NotificationMailbox,
    id: &str,
) -> Option<Value> {
    let NotificationMailbox {
        key,
        binding,
        head,
        tail,
    } = mailbox;
    let position = locate_mailbox_message(routes, key, binding, head, tail, id)
        .await
        .ok()??;
    let sealed = head.sealed.checked_mul(PROJECT_MESSAGES_PER_SEGMENT)?;
    let message = if position < sealed {
        let page = read_mailbox_segment(
            routes,
            key,
            binding,
            position / PROJECT_MESSAGES_PER_SEGMENT,
        )
        .await
        .ok()?;
        page.get(position % PROJECT_MESSAGES_PER_SEGMENT)?.clone()
    } else {
        head.messages
            .iter()
            .chain(tail.iter())
            .nth(position - sealed)?
            .clone()
    };
    (message["id"] == id
        && message["revision"].as_u64().is_some_and(|value| value > 0)
        && matches!(
            message["state"].as_str(),
            Some("submitted" | "input_confirmed")
        ))
    .then_some(message)
}

async fn view_change(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    project: &str,
    row: &Value,
    mailboxes: &mut HashMap<String, Option<NotificationMailbox>>,
) -> Result<Option<Value>, RouteStorageError> {
    if row["owner"] != owner || row["request"]["projectPath"] != project {
        return Err(invalid("Scope change escaped its owned project").into());
    }
    if row
        .get("tenant")
        .is_none_or(|tenant| !tenant.is_null() && !tenant.is_string())
    {
        return Err(invalid("Invalid scope change tenant").into());
    }
    let row_tenant = row["tenant"].as_str().filter(|tenant| !tenant.is_empty());
    if tenant != row_tenant {
        return Ok(None);
    }
    if !row["revocations"].is_array() || row["changeId"].as_str().is_none_or(str::is_empty) {
        return Err(invalid("Invalid scope change receipt").into());
    }
    let notifications = row["notifications"]
        .as_array()
        .ok_or_else(|| invalid("Invalid scope change notifications"))?;
    let mut evidence = Map::new();
    for notification in notifications {
        if notification["state"] == "submitted" {
            let recipient = notification["recipientId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid("Missing scope notification recipient"))?;
            let id = notification["messageId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid("Missing scope notification identity"))?;
            let mailbox = match mailboxes.entry(recipient.to_owned()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(NotificationMailbox::load(routes, owner, project, recipient).await)
                }
            };
            if let Some(mailbox) = mailbox {
                if let Some(message) = notification_evidence(routes, mailbox, id).await {
                    evidence.insert(recipient.to_owned(), message);
                }
            }
        }
    }
    Ok(Some(pd_sc_build_view(row, &evidence)))
}

pub(in crate::routes) async fn view_owned(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    project: &str,
    row: &Value,
) -> Result<Value, RouteStorageError> {
    view_change(routes, owner, tenant, project, row, &mut HashMap::new())
        .await?
        .ok_or_else(|| invalid("Scope change escaped its tenant"))
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    project: &str,
    command: Option<&str>,
) -> Result<Value, ProjectRouteError> {
    let key = dispatch_project_key(owner, project);
    let mut views = Vec::new();
    let mut mailboxes = HashMap::new();
    for row in rows(routes, owner, project, &key, command).await? {
        if let Some(view) =
            view_change(routes, owner, tenant, project, &row, &mut mailboxes).await?
        {
            views.push(view);
        }
    }
    Ok(json!({"scopeChanges":views}))
}
