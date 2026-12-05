//! Project scope removal uses the grant CAS before attempting delivery effects.

use super::{
    admission::{CAS_ATTEMPTS, append_document},
    *,
};
use std::{collections::HashSet, sync::Arc};
use tofu_contracts::project_dispatch::{COORDINATION_BINDING_NAMESPACE, SCOPE_WRITES_CAPABILITY};
use tofu_project::deep_retire_part3::pd_sc_validate_attempt;
use tofu_project::dispatch_changes_budget::{
    sc_append_plan, sc_command_identity, sc_record_outcome,
};

// contracts/project_scope_change_v1.schema.json limits and $defs.id.
const MAX_CHANGES: usize = 128;
const MAX_TARGETS: usize = 128;
const MAX_CHANGE_BYTES: usize = 262_144;
const MAX_ID: usize = 256;
const COLLECTION: &str = "scope_changes";

fn invalid() -> Error {
    Error::Refused(RetryRefusal::InvalidRecord)
}

fn in_scope(conversation: &Conversation, project: &str) -> bool {
    let meta = &conversation.metadata;
    meta["settings"]["projectPath"] == project
        && [meta, &meta["settings"]]
            .iter()
            .all(|entry| entry["archived"] != true && entry["readOnly"] != true)
}

fn tenant(row: &Value) -> Option<&str> {
    row["tenant"].as_str().filter(|tenant| !tenant.is_empty())
}

impl Dispatch<'_> {
    async fn scope_change_document(&self, id: &str) -> Result<Option<(u64, Value)>, Error> {
        let query = self.document(COLLECTION, &seg_key(id)).await;
        let envelope = match query {
            Ok(envelope) => envelope,
            Err(Error::Missing) => return Ok(None),
            Err(error) => return Err(error),
        };
        let row = &envelope["value"]["record"];
        if row["changeId"] != id
            || row["request"]["projectPath"] != self.project
            || envelope["value"]["sequence"]
                .as_u64()
                .is_none_or(|value| value == 0)
        {
            return Err(invalid());
        }
        if row["owner"] != self.principal.owner || tenant(row) != self.principal.tenant {
            return Err(Error::Refused(RetryRefusal::Forbidden));
        }
        let version = envelope["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or_else(invalid)?;
        Ok(Some((version, envelope["value"].clone())))
    }

    async fn scope_assignment_snapshot(&self) -> Result<Vec<DispatchDocument>, Error> {
        let prefix = format!("{}:assignments:", self.history_key());
        let mut cursor = String::new();
        let mut results = Vec::new();
        let mut identities = HashSet::new();
        loop {
            let rows = self
                .routes
                .query(
                    "project.dispatch.list",
                    object(json!({
                        "user_id":self.principal.owner,"project_path":self.project,
                        "collection":"assignments","after_key":cursor,
                    })),
                )
                .await?;
            let rows = rows.as_array().ok_or_else(invalid)?;
            if rows.is_empty() {
                return Ok(results);
            }
            for row in rows {
                let key = row["key"]
                    .as_str()
                    .filter(|key| *key > cursor.as_str())
                    .ok_or_else(invalid)?;
                let storage_id = key.strip_prefix(&prefix).ok_or_else(invalid)?;
                let envelope = self.document("assignments", storage_id).await?;
                let value = &envelope["value"];
                let segmented = value.get("record").is_some();
                let record = if segmented { &value["record"] } else { value };
                let id = identity(&record["id"])?;
                let hash = seg_key(id);
                if (segmented && hash != storage_id)
                    || (!segmented && id != storage_id)
                    || record["grant"]["owner"] != self.principal.owner
                    || record["request"]["projectPath"] != self.project
                    || !identities.insert(id.to_owned())
                {
                    return Err(invalid());
                }
                let (direct, wrapped) = if segmented {
                    (Value::Null, envelope.clone())
                } else {
                    (envelope.clone(), Value::Null)
                };
                let document = DispatchDocument::resolve_envelopes(id, &hash, direct, wrapped)
                    .map_err(|_| invalid())?
                    .ok_or_else(invalid)?;
                results.push(document);
                cursor = key.to_owned();
            }
        }
    }

    async fn scope_source(&self, request: &Value) -> Result<(Value, u64), Error> {
        if request["projectPath"] != self.project {
            return Err(Error::InvalidInput);
        }
        let coordinator_id = identity(&request["coordinatorId"])?;
        let source = &request["authorizationSource"];
        if !source.as_object().is_some_and(|fields| fields.len() == 3) {
            return Err(Error::InvalidInput);
        }
        let source_id = identity(&source["conversationId"])?;
        let turn_id = identity(&source["turnId"])?;
        let (coordinator, participant) = tokio::try_join!(
            self.conversation(coordinator_id),
            self.conversation(source_id)
        )?;
        if !in_scope(&coordinator, &self.project) || !in_scope(&participant, &self.project) {
            return Err(Error::Refused(RetryRefusal::Forbidden));
        }
        let envelope = self
            .record_envelope(COORDINATION_BINDING_NAMESPACE, &self.project)
            .await?;
        let binding = &envelope["value"];
        if binding["projectPath"] != self.project
            || binding["conversationId"] != coordinator_id
            || binding["availability"] != "available"
        {
            return Err(Error::Refused(RetryRefusal::BindingChanged));
        }
        let binding_version = envelope["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or(Error::Refused(RetryRefusal::BindingChanged))?;
        let turn = self
            .routes
            .query(
                "turn.get",
                object(json!({
                    "user_id":self.principal.owner,"conversation_id":source_id,"turn_id":turn_id,
                    "include_projection":false,
                })),
            )
            .await?;
        if turn["actor"] != "human"
            || turn["conversationId"] != source_id
            || turn["turnId"] != turn_id
            || turn["projectionRevision"] != source["projectionRevision"]
            || turn["projectionRevision"]
                .as_u64()
                .is_none_or(|revision| revision == 0)
        {
            return Err(invalid());
        }
        let turn_witness = json!({
            "conversation_id":source_id,"turn_id":turn_id,
            "attempt_id":turn["currentAttemptId"].as_str().unwrap_or_default(),
            "projection_revision":turn["projectionRevision"],"status":turn["status"],
        });
        Ok((turn_witness, binding_version))
    }

    pub(super) async fn stage_scope_change(
        &self,
        request: Value,
        subject: &str,
        command: &str,
    ) -> Result<Value, Error> {
        let key = self.history_key();
        let id =
            sc_command_identity(&key, &json!(command), MAX_ID).map_err(|_| Error::InvalidInput)?;
        let targets = request["targets"]
            .as_array()
            .filter(|targets| targets.len() <= MAX_TARGETS)
            .ok_or(Error::InvalidInput)?;
        if !matches!(request["kind"].as_str(), Some("shrink" | "stop_project"))
            || !request["note"]
                .as_str()
                .is_some_and(|note| note.chars().count() <= 2048)
        {
            return Err(Error::InvalidInput);
        }
        if targets.iter().any(|pin| {
            !pin.as_object().is_some_and(|fields| fields.len() == 2)
                || identity(&pin["assignmentId"]).is_err()
                || pin["grantRevision"]
                    .as_i64()
                    .is_none_or(|revision| revision <= 0)
        }) {
            return Err(Error::InvalidInput);
        }
        self.ensure_legacy_cutover().await?;
        for _ in 0..CAS_ATTEMPTS {
            if let Some((_, previous)) = self.scope_change_document(&id).await? {
                let row = &previous["record"];
                return if row["request"] == request && row["subject"] == subject {
                    Ok(row.clone())
                } else {
                    Err(invalid())
                };
            }
            let (revision, mut head) = self.grant_head().await?;
            let count = head["counts"]["scopeChanges"]
                .as_u64()
                .filter(|count| *count < MAX_CHANGES as u64)
                .ok_or_else(invalid)?;
            let (witness, binding_version) = self.scope_source(&request).await?;
            let mut documents = if request["kind"] == "stop_project"
                || request["authorizationSource"]["conversationId"] != request["coordinatorId"]
            {
                self.scope_assignment_snapshot().await?
            } else {
                let mut documents = Vec::with_capacity(targets.len());
                for pin in targets {
                    documents.push(
                        self.active_document("assignments", identity(&pin["assignmentId"])?)
                            .await?,
                    );
                }
                documents
            };
            let mut rows = Vec::with_capacity(documents.len());
            for document in &documents {
                let mut row = document.record().clone();
                if row["grant"]["tenant"].is_null() {
                    row["grant"]["tenant"] = json!("");
                }
                rows.push(row);
            }
            let plan = sc_append_plan(
                &json!({"assignments":rows}),
                &request,
                self.principal.owner,
                self.principal.tenant.unwrap_or_default(),
                subject,
                &id,
                &json!(self.now),
                MAX_CHANGES - count as usize,
                MAX_ID,
            )
            .map_err(|_| invalid())?;
            let mut change = plan["change"].clone();
            change["tenant"] = json!(self.principal.tenant);
            if serde_json::to_vec(&change).map_err(|_| invalid())?.len() > MAX_CHANGE_BYTES {
                return Err(Error::InvalidInput);
            }
            let selected: HashSet<_> = plan["selected_ids"]
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(identity)
                .collect::<Result<_, _>>()?;
            let mut changes = Vec::new();
            for document in &mut documents {
                if !selected.contains(identity(&document.record()["id"])?) {
                    continue;
                }
                self.require_owner(document.record())?;
                identity(&document.record()["request"]["recipientId"])?;
                let grant = &mut document.record_mut()["grant"];
                grant["revision"] = json!(
                    grant["revision"]
                        .as_i64()
                        .and_then(|value| value.checked_add(1))
                        .ok_or_else(invalid)?
                );
                grant["revoked"] = Value::Bool(true);
                changes.push(json!({
                    "collection":"assignments","id":document.storage_id,
                    "expected_version":document.version,"value":document.stored_value(),
                }));
            }
            changes.extend(append_document(&mut head, "scopeChanges", change.clone())?);
            let payload = json!({
                "user_id":self.principal.owner,"project_path":self.project,"expected_revision":revision,
                "head":head,"changes":changes,"turn_witnesses":[witness],
                "coordination_binding_version":binding_version,
            });
            let command = format!(
                "project-scope-change:{:x}",
                Sha256::digest(payload.to_string().as_bytes())
            );
            match self
                .routes
                .command("project.dispatch.commit", object(payload), Some(command))
                .await
            {
                Ok(receipt) if receipt["version"].as_u64() == revision.checked_add(1) => {
                    return Ok(change);
                }
                Ok(_) => return Err(invalid()),
                Err(error) if error.code == "database_conflict" || error.retryable => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(invalid())
    }
}

// Recorded Attempt terminal states used by the existing scope-change outcome contract.
const TERMINAL: &[&str] = &[
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "superseded",
    "cancelled",
];

impl Dispatch<'_> {
    async fn scope_outcome(
        &self,
        change_id: &str,
        collection: &str,
        target: &str,
        outcome: &Value,
    ) -> Result<Value, Error> {
        let terminal = TERMINAL.iter().map(|status| (*status).to_owned()).collect();
        for _ in 0..CAS_ATTEMPTS {
            let (version, mut document) = self
                .scope_change_document(change_id)
                .await?
                .ok_or(Error::Missing)?;
            let updated = sc_record_outcome(
                document["record"].clone(),
                collection,
                target,
                outcome,
                &terminal,
                MAX_ID,
            )
            .map_err(|_| invalid())?;
            if document["record"] == updated {
                return Ok(updated);
            }
            document["record"] = updated.clone();
            let payload = json!({
                "user_id":self.principal.owner,"project_path":self.project,
                "changes":[{
                    "collection":COLLECTION,"id":seg_key(change_id),"expected_version":version,
                    "value":document,
                }],
            });
            let command = format!(
                "project-scope-outcome:{:x}",
                Sha256::digest(payload.to_string().as_bytes())
            );
            match self
                .routes
                .command("project.dispatch.commit", object(payload), Some(command))
                .await
            {
                Ok(receipt) if receipt["version"].as_u64() == version.checked_add(1) => {
                    return Ok(updated);
                }
                Ok(_) => return Err(invalid()),
                Err(error) if error.code == "database_conflict" || error.retryable => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(invalid())
    }

    async fn revoked_attempt(&self, revocation: &Value, id: &str) -> Result<Value, Error> {
        let attempt = self
            .routes
            .query(
                "turn.attempt.get",
                object(json!({
                    "user_id":self.principal.owner,"attempt_id":id,"include_execution_config":false,
                })),
            )
            .await?;
        pd_sc_validate_attempt(revocation, &attempt, self.principal.owner, true)
            .map_err(|_| invalid())?;
        Ok(attempt)
    }

    async fn cancel_scope_target(
        &self,
        change_id: &str,
        revocation: &Value,
    ) -> Result<Value, Error> {
        let id = identity(&revocation["execution"]["attemptId"])?;
        let attempt = self.revoked_attempt(revocation, id).await?;
        if let Some(status) = attempt["status"]
            .as_str()
            .filter(|status| TERMINAL.contains(status))
        {
            return Ok(json!({"state":"terminal","status":status,"error":""}));
        }
        if !matches!(attempt["status"].as_str(), Some("pending" | "running")) {
            return Err(invalid());
        }
        let task_id = format!("conversation-attempt:{id}");
        let binding = attempt["taskId"].as_str().unwrap_or_default();
        if binding.is_empty() && attempt["status"] == "pending" {
            let queued = self.routes.command("turn.attempt.dispatch_worker", object(json!({
                "user_id":self.principal.owner,"attempt_id":id,"project_scope_change_id":change_id,
                "principal":{
                    "kind":"user","subject_id":self.principal.owner.to_string(),
                    "owner_user_id":self.principal.owner,"tenant_id":self.principal.tenant,"scopes":[],
                },
            })), Some(format!("project-scope-cancel-unstarted:{change_id}:{id}"))).await;
            if let Err(error) = queued {
                if error.code != "database_conflict" {
                    return Err(error.into());
                }
            }
        } else if binding != task_id {
            return Err(invalid());
        }
        let job = self
            .routes
            .query(
                "worker_job.get",
                object(json!({
                    "user_id":self.principal.owner,"task_id":task_id,
                })),
            )
            .await?;
        if job["taskId"] != task_id
            || job["payload"]["attemptId"] != id
            || job["payload"]["turnId"] != revocation["execution"]["turnId"]
            || job["payload"]["conversationId"] != revocation["recipientId"]
        {
            return Err(invalid());
        }
        let mut signaled = job["cancelRequestedAtMs"].as_u64().is_some_and(|at| at > 0);
        if !signaled {
            let now = now_millis();
            let receipt = self
                .routes
                .command(
                    "worker_job.request_cancel",
                    object(json!({
                        "user_id":self.principal.owner,"task_id":task_id,"now_ms":now,
                        "reason":"project_scope_change",
                    })),
                    Some(format!("project-scope-cancel:{change_id}:{id}:{now}")),
                )
                .await?;
            signaled = receipt["accepted"] == true
                && receipt["job"]["cancelRequestedAtMs"]
                    .as_u64()
                    .is_some_and(|at| at > 0);
            if receipt["job"]["taskId"] != task_id
                || (receipt["accepted"] != true && receipt["alreadyTerminal"] != true)
            {
                return Err(invalid());
            }
        }
        let observed = self.revoked_attempt(revocation, id).await?;
        if let Some(status) = observed["status"]
            .as_str()
            .filter(|status| TERMINAL.contains(status))
        {
            return Ok(json!({"state":"terminal","status":status,"error":""}));
        }
        if !signaled || !matches!(observed["status"].as_str(), Some("pending" | "running")) {
            return Err(invalid());
        }
        Ok(json!({"state":"signaled","status":"abort_signaled","error":""}))
    }
}

struct ScopeMailbox {
    store: Arc<dyn crate::routes::ApiStoragePort>,
    owner: i64,
    binding: String,
}

impl tofu_turn_lifecycle::project_mailbox_write::MailboxStore for ScopeMailbox {
    type Error = RouteStorageError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, Self::Error> {
        self.store.query("record.get", &object(json!({
            "user_id":self.owner,"namespace":namespace,"key":key,"project_mailbox_binding":self.binding,
        })))
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, Self::Error> {
        let mut payload = json!({
            "user_id":self.owner,"namespace":namespace,"key":key,"value":value,
            "project_mailbox_binding":self.binding,
        });
        if let Some(version) = expected {
            payload["expected_version"] = json!(version);
        }
        match self.store.command("record.put", &object(payload), command) {
            Ok(receipt) if receipt["version"].is_u64() => Ok(Some(receipt)),
            Ok(_) => Err(self.error("database_integrity", "Invalid project mailbox receipt")),
            Err(error) if error.code == "database_conflict" => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn retryable(error: &Self::Error) -> bool {
        error.retryable
    }

    fn error(&self, code: &str, detail: &str) -> Self::Error {
        RouteStorageError::new(code, detail, false, None, None)
    }
}

fn effect_error(error: Error) -> String {
    match error {
        Error::Storage(error) => error.code,
        Error::Missing => "not_found".into(),
        Error::Unsupported => "project_dispatch_scope_unavailable".into(),
        _ => "project_dispatch_refused".into(),
    }
}

impl Dispatch<'_> {
    async fn scope_notice(&self, change: &Value, recipient: &str) -> Result<Value, Error> {
        use tofu_project::deep_retire_part3::pd_sc_notification_body;
        use tofu_turn_lifecycle::project_domain::{mailbox_binding_json, prepare_submit_message};
        use tofu_turn_lifecycle::project_mailbox_write;

        let sender = identity(&change["request"]["authorizationSource"]["conversationId"])?;
        let (source, recipient_conversation) =
            tokio::try_join!(self.conversation(sender), self.conversation(recipient))?;
        if !in_scope(&source, &self.project) || !in_scope(&recipient_conversation, &self.project) {
            return Err(Error::Refused(RetryRefusal::Forbidden));
        }
        let raw = mailbox_binding_json(self.principal.owner, &self.project, recipient);
        let key = format!("{:x}", Sha256::digest(raw.as_bytes()));
        let binding =
            json!({"owner":self.principal.owner,"project":self.project,"recipient":recipient});
        let prepared = prepare_submit_message(
            &key,
            sender,
            &pd_sc_notification_body(change),
            "",
            "",
            i64::try_from(now_millis()).map_err(|_| invalid())?,
            project_mailbox_write::limit("messageChars"),
            project_mailbox_write::limit("messageBytes"),
        )
        .map_err(|_| invalid())?;
        let mailbox = ScopeMailbox {
            store: self.routes.store_arc(),
            owner: self.principal.owner,
            binding: raw,
        };
        let message = tokio::task::spawn_blocking(move || {
            project_mailbox_write::append(&mailbox, &key, &binding, &prepared)
        })
        .await
        .map_err(|_| invalid())??;
        if !message["id"].is_string() {
            return Err(invalid());
        }
        Ok(message)
    }

    async fn retry_scope_change(&self, id: &str) -> Result<Value, Error> {
        let (_, document) = self
            .scope_change_document(id)
            .await?
            .ok_or(Error::Missing)?;
        let change = &document["record"];
        let revocations = change["revocations"].as_array().ok_or_else(invalid)?;
        for revocation in revocations {
            if matches!(
                revocation["cancellation"]["state"].as_str(),
                Some("unbound" | "terminal")
            ) {
                continue;
            }
            let assignment = identity(&revocation["assignmentId"])?;
            let outcome = match self.cancel_scope_target(id, revocation).await {
                Ok(outcome) => outcome,
                Err(error) => json!({"state":"failed","status":"","error":effect_error(error)}),
            };
            self.scope_outcome(id, "revocations", assignment, &outcome)
                .await?;
        }
        let notifications = change["notifications"].as_array().ok_or_else(invalid)?;
        for notification in notifications {
            if notification["state"] == "submitted" {
                continue;
            }
            let recipient = identity(&notification["recipientId"])?;
            let outcome = match self.scope_notice(change, recipient).await {
                Ok(message) => {
                    let outcome = json!({
                        "recipientId":recipient,"state":"submitted","messageId":message["id"],"error":"",
                    });
                    outcome
                }
                Err(error) => json!({
                    "recipientId":recipient,"state":"failed","messageId":"","error":effect_error(error),
                }),
            };
            self.scope_outcome(id, "notifications", recipient, &outcome)
                .await?;
        }
        let (_, document) = self
            .scope_change_document(id)
            .await?
            .ok_or(Error::Missing)?;
        crate::routes::projects::scope_change_history::view_owned(
            self.routes,
            self.principal.owner,
            self.principal.tenant,
            &self.project,
            &document["record"],
        )
        .await
        .map_err(Error::from)
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::routes::project_workspace) async fn write(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    input: Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let dispatch = context(routes, auth, &input)?;
        let capability = routes.query("system.schema_version", Map::new()).await?;
        if capability[SCOPE_WRITES_CAPABILITY] != 1
            || (capability["projectConsultationOwnerOnly"] == true && auth.tenant_id.is_some())
        {
            return Err(Error::Unsupported);
        }
        if path.ends_with("/retry") {
            return dispatch
                .retry_scope_change(identity(&input["changeId"])?)
                .await;
        }
        let command = super::admission::request_command(headers)?;
        let default_subject;
        let subject = if auth.account_user_id.is_empty() {
            default_subject = format!("user:{}", dispatch.principal.owner);
            &default_subject
        } else {
            &auth.account_user_id
        };
        let change = dispatch
            .stage_scope_change(Value::Object(input), subject, command)
            .await?;
        dispatch
            .retry_scope_change(identity(&change["changeId"])?)
            .await
    }
    .await;
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}
