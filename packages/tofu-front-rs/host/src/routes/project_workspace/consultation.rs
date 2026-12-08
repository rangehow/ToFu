//! Public dispatch for existing, finite tool-free project consultation grants.

mod admission;
mod history;
mod migration;
pub(super) mod publication;
pub(super) mod responsibility;
pub(super) mod scope_change;
pub(super) use admission::authorize;
pub(in crate::routes) use history::{
    read_assignment_history, read_batch_receipt, read_router_worker_summary,
};

use super::*;
use crate::routes::{now_millis, RouteStorageError};
use sha2::{Digest, Sha256};
use tofu_contracts::project_dispatch::{
    dependency_references, result_revision, rework_reference, segmented_ready,
    tool_free_consultation_profile, DependencyScope, DispatchDocument, ProjectDependency,
    ProjectDependencyGraph, LINKED_REWORK_CAPABILITY, SEGMENTED_GRANTS_CAPABILITY,
};
use tofu_project::dispatch_continuation_delegation::cont_execution_status;
use tofu_project::dispatch_repo_core::{
    repo_record_review_apply, svc_build_view, svc_project_result, svc_validate_bound_exec,
};
use tofu_project::dispatch_repo_ext::seg_key;
use tofu_project::dispatch_retry::{
    plan_assignment_retry, plan_batch_retry, AssignmentRetry, OwnedConversation, RetryEvidence,
    RetryPlan, RetryPrincipal, RetryRefusal,
};

enum Error {
    InvalidInput,
    Missing,
    InvalidHistory,
    Unsupported,
    Refused(RetryRefusal),
    Storage(RouteStorageError),
}

impl From<RouteStorageError> for Error {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

impl Error {
    fn problem(&self, method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
        let (status, code, detail) = match self {
            Self::InvalidInput => (StatusCode::BAD_REQUEST, "bad_request", "A project path, dispatch identity and valid operation fields are required."),
            Self::Missing => (StatusCode::NOT_FOUND, "not_found", "The dispatch record does not exist in the owned project."),
            Self::InvalidHistory => (StatusCode::BAD_REQUEST, "bad_request", "Invalid assignment history query or cursor."),
            Self::Unsupported | Self::Refused(RetryRefusal::RequiresSpecializedAdmission) => (
                StatusCode::NOT_IMPLEMENTED,
                "project_dispatch_scope_unavailable",
                "This assignment requires execution or dependency evidence outside the available native project dispatch capabilities.",
            ),
            Self::Refused(RetryRefusal::Forbidden) => (StatusCode::FORBIDDEN, "forbidden", "The dispatch grant is outside this owner or tenant."),
            Self::Refused(_) => (StatusCode::CONFLICT, "project_dispatch_refused", "The project dispatch grant or its live evidence changed."),
            Self::Storage(error) => return v4_storage_problem(method, error, path, request_id, true),
        };
        v4_problem_with_code(method, status, code, detail, path, request_id)
    }

    fn child_status(&self) -> (&'static str, &'static str) {
        match self {
            Self::Unsupported | Self::Refused(RetryRefusal::RequiresSpecializedAdmission) => {
                ("deferred", "")
            }
            Self::Refused(
                RetryRefusal::Revoked | RetryRefusal::Stopped | RetryRefusal::Expired,
            ) => ("aborted", ""),
            Self::Refused(_) => ("deferred", ""),
            _ => ("unknown", "dispatch_unconfirmed"),
        }
    }
}

struct Conversation {
    id: String,
    metadata: Value,
    stop: Option<f64>,
}

impl Conversation {
    fn witness(&self, owner: i64) -> OwnedConversation<'_> {
        OwnedConversation {
            id: &self.id,
            owner,
            canonical_project: self.metadata["settings"]["projectPath"]
                .as_str()
                .unwrap_or(""),
            metadata: &self.metadata,
            last_stop_seconds: self.stop,
        }
    }
}

struct Candidate {
    id: String,
    version: u64,
    row: Value,
    coordinator: Conversation,
    recipient: Conversation,
    source_turn: Value,
    dependencies: Vec<Value>,
}

impl Candidate {
    fn witness<'a>(&'a self, context: &'a Dispatch<'_>, binding: &'a Value) -> AssignmentRetry<'a> {
        AssignmentRetry {
            id: &self.id,
            record_version: self.version,
            assignment: &self.row,
            evidence: RetryEvidence {
                binding,
                coordinator: self.coordinator.witness(context.principal.owner),
                recipient: self.recipient.witness(context.principal.owner),
                source_turn: &self.source_turn,
                source_owner: context.principal.owner,
                dependencies: &self.dependencies,
                now_seconds: context.now,
            },
        }
    }
}

struct Dispatch<'a> {
    routes: &'a NativeRoutes,
    project: String,
    principal: RetryPrincipal<'a>,
    now: f64,
    text_dependencies: bool,
    linked_rework: bool,
    segmented_grants: bool,
    file_grants: bool,
    file_dependencies: bool,
}

enum ExecutionProjection {
    Full,
    Preview(usize),
    Metadata,
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("internal dispatch payload is an object"),
    }
}

fn supported_request(row: &Value, file_grants: bool) -> bool {
    let request = &row["request"];
    let id = row["id"].as_str().unwrap_or_default();
    dependency_references(request, id).is_some()
        && rework_reference(request, id).is_ok()
        && ((request["budget"]["maxModelRequests"].as_u64() == Some(1)
            && tool_free_consultation_profile(&request["profile"]))
            || (file_grants
                && tofu_contracts::project_file_grant::FileGrantLimits::from_request(request)
                    .is_some()
                && tofu_project::dispatch_core::scope_validate_profile_rules(&request["profile"])
                    .is_ok()))
        && ["delegation", "coordinatorWake"]
            .iter()
            .all(|field| request[*field].is_null())
        && ["attachments", "acceptance"].iter().all(|field| {
            request
                .get(*field)
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
        })
        && ["steerId", "ownerDelegation", "guidanceId"]
            .iter()
            .all(|field| request["authorizationSource"].get(*field).is_none())
}

fn identity(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        })
        .ok_or(Error::InvalidInput)
}

impl Dispatch<'_> {
    fn supports(&self, row: &Value) -> bool {
        let request = &row["request"];
        let id = row["id"].as_str().unwrap_or_default();
        supported_request(row, self.file_grants)
            && dependency_references(request, id).is_some_and(|references| {
                references.iter().all(|reference| {
                    if reference["checkpointSha"].is_string() {
                        self.file_dependencies
                    } else {
                        self.text_dependencies
                    }
                })
            })
            && rework_reference(request, id)
                .is_ok_and(|reference| self.linked_rework || reference.is_none())
    }

    async fn document(&self, collection: &str, id: &str) -> Result<Value, Error> {
        let record = self
            .routes
            .query(
                "project.dispatch.get",
                object(json!({
                    "user_id":self.principal.owner, "project_path":self.project,
                    "collection":collection, "id":id,
                })),
            )
            .await?;
        if record.is_null() {
            return Err(Error::Missing);
        }
        Ok(record)
    }

    async fn record(&self, namespace: &str, identity: &str) -> Result<Value, Error> {
        if namespace == tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE {
            return self
                .coordination_binding(identity)
                .await
                .map(|(_, binding)| binding);
        }
        Ok(self.record_envelope(namespace, identity).await?["value"].clone())
    }

    async fn coordination_binding(&self, identity: &str) -> Result<(u64, Value), Error> {
        use tofu_contracts::project_dispatch::{
            coordination_binding_epoch, COORDINATION_BINDING_NAMESPACE,
        };
        let envelope = self
            .record_envelope(COORDINATION_BINDING_NAMESPACE, identity)
            .await?;
        let mut binding = envelope["value"].clone();
        if binding.is_null() {
            return Ok((0, binding));
        }
        let version = envelope["version"].as_u64().unwrap_or(0);
        let epoch = coordination_binding_epoch(&binding, version)
            .ok_or(Error::Refused(RetryRefusal::BindingChanged))?;
        let fields = binding
            .as_object_mut()
            .expect("validated coordination binding");
        fields.insert("revision".to_owned(), json!(epoch));
        fields
            .entry("availability".to_owned())
            .or_insert_with(|| json!("available"));
        Ok((version, binding))
    }

    async fn record_envelope(&self, namespace: &str, identity: &str) -> Result<Value, Error> {
        let key = format!(
            "{}:{:x}",
            self.principal.owner,
            Sha256::digest(identity.as_bytes())
        );
        let record = self
            .routes
            .query(
                "record.get",
                object(json!({
                    "namespace":namespace,"key":key,"user_id":self.principal.owner,
                })),
            )
            .await?;
        Ok(record)
    }

    async fn dispatch_document(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<Option<DispatchDocument>, Error> {
        let optional = |record| match record {
            Err(Error::Missing) => Ok(Value::Null),
            otherwise => otherwise,
        };
        let hashed = seg_key(id);
        let (direct, segmented) = tokio::join!(
            self.document(collection, id),
            self.document(collection, &hashed),
        );
        DispatchDocument::resolve_envelopes(id, &hashed, optional(direct)?, optional(segmented)?)
            .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))
    }

    async fn active_document(&self, collection: &str, id: &str) -> Result<DispatchDocument, Error> {
        let document = self
            .dispatch_document(collection, id)
            .await?
            .ok_or(Error::Missing)?;
        if document.is_segmented() {
            let head = self.document("head", "root").await?;
            if !segmented_ready(&head["value"]) {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
        }
        Ok(document)
    }

    async fn conversation(&self, id: &str) -> Result<Conversation, Error> {
        let conversation = self
            .routes
            .query(
                "conversation.get",
                object(json!({
                    "conv_id":id,"user_id":self.principal.owner,"derive_messages":false,
                })),
            )
            .await?;
        let mut latest = None;
        for namespace in ["project.dispatch.stop.v1", "conversation.pending_abort.v1"] {
            let stop = self.record(namespace, id).await?;
            if stop.is_null() {
                continue;
            }
            let time = stop["occurredAt"]
                .as_f64()
                .filter(|time| time.is_finite() && *time >= 0.0)
                .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
            if stop["owner"] != self.principal.owner || stop["conversationId"] != id {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
            latest = Some(latest.map_or(time, |previous: f64| previous.max(time)));
        }
        Ok(Conversation {
            id: id.into(),
            metadata: conversation["metadata"].clone(),
            stop: latest,
        })
    }

    fn require_owner(&self, row: &Value) -> Result<(), Error> {
        if row["grant"]["owner"] != self.principal.owner
            || row["grant"].get("tenant") != Some(&json!(self.principal.tenant))
        {
            return Err(Error::Refused(RetryRefusal::Forbidden));
        }
        Ok(())
    }

    async fn dependency_states(&self, row: &Value, binding: &Value) -> Result<Vec<Value>, Error> {
        let Some(mut graph) = ProjectDependencyGraph::new(row) else {
            return Ok(Vec::new());
        };
        let scope = DependencyScope {
            owner: self.principal.owner as u64,
            tenant: &row["grant"]["tenant"],
            project: &self.project,
        };
        while let Some(id) = graph.next_assignment() {
            let assignment = match self.active_document("assignments", &id).await {
                Ok(document) => document.into_record(),
                Err(Error::Missing) => continue,
                Err(error) => return Err(error),
            };
            let mut node = ProjectDependency {
                assignment,
                ..Default::default()
            };
            let prior = &node.assignment;
            if self.require_owner(prior).is_ok() {
                if let Some((recipient, coordinator)) = prior["request"]["recipientId"]
                    .as_str()
                    .zip(prior["request"]["coordinatorId"].as_str())
                {
                    let (recipient, coordinator) = tokio::try_join!(
                        self.conversation(recipient),
                        self.conversation(coordinator)
                    )?;
                    node.participants_valid =
                        [&recipient, &coordinator].iter().all(|participant| {
                            let meta = &participant.metadata;
                            meta["settings"]["projectPath"] == self.project
                                && [meta, &meta["settings"]]
                                    .iter()
                                    .all(|row| row["archived"] != true && row["readOnly"] != true)
                        });
                    node.stopped = prior["grant"]["createdAt"].as_f64().is_some_and(|created| {
                        [recipient.stop, coordinator.stop]
                            .into_iter()
                            .flatten()
                            .any(|stop| stop >= created)
                    });
                    if let Some((attempt, turn)) = prior["execution"]["attemptId"]
                        .as_str()
                        .zip(prior["execution"]["turnId"].as_str())
                    {
                        (node.attempt, node.turn) = tokio::try_join!(
                            self.routes.query("turn.attempt.get", object(json!({
                                "user_id":self.principal.owner,"attempt_id":attempt,"include_execution_config":true,
                            }))),
                            self.routes.query("turn.get", object(json!({
                                "user_id":self.principal.owner,"conversation_id":recipient.id,
                                "turn_id":turn,"include_projection":false,
                            }))),
                        )?;
                        if prior["request"]["profile"]["mode"] == "files" {
                            node.workspace =
                                publication::read_workspace(self, prior, &node.attempt)
                                    .await?
                                    .unwrap_or(Value::Null);
                        }
                    }
                }
            }
            graph.add(id, node, &scope);
        }
        Ok(graph.states(&scope, binding))
    }

    async fn candidate(
        &self,
        id: &str,
        row: &Value,
        version: u64,
        binding: &Value,
    ) -> Result<Candidate, Error> {
        self.require_owner(row)?;
        let request = &row["request"];
        let text = |field| {
            request[field]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(Error::Refused(RetryRefusal::InvalidRecord))
        };
        let coordinator = self.conversation(text("coordinatorId")?).await?;
        let recipient = self.conversation(text("recipientId")?).await?;
        let source_turn = self
            .routes
            .query(
                "turn.get",
                object(json!({
                    "conversation_id":coordinator.id, "user_id":self.principal.owner,
                    "turn_id":request["authorizationSource"]["turnId"],"include_projection":false,
                })),
            )
            .await?;
        let dependencies = if self.supports(row) {
            self.dependency_states(row, binding).await?
        } else {
            Vec::new()
        };
        Ok(Candidate {
            id: id.into(),
            row: row.clone(),
            version,
            coordinator,
            recipient,
            source_turn,
            dependencies,
        })
    }

    async fn enqueue(&self, row: &Value, association: &Value) -> Result<(), Error> {
        let refusal = || Error::Refused(RetryRefusal::InvalidRecord);
        let attempt_id = association["attemptId"].as_str().ok_or_else(refusal)?;
        let task_id = format!("conversation-attempt:{attempt_id}");
        let attempt = self.routes.query("turn.attempt.get", object(json!({
            "user_id":self.principal.owner,"attempt_id":attempt_id,"include_execution_config":true,
        }))).await?;
        let expected_admission = json!({
            "version":1,"owner":self.principal.owner,"tenant":self.principal.tenant,
            "projectPath":self.project,"assignmentId":row["id"],"revision":row["grant"]["revision"],
            "recipientId":row["request"]["recipientId"],
        });
        let marker = if row["request"]["profile"]["mode"] == "files" {
            tofu_contracts::project_file_grant::MARKER
        } else {
            "_projectConsultationV1"
        };
        if !attempt["config"][marker].is_string()
            || attempt["config"]["_projectDispatchAdmission"] != expected_admission
        {
            return Err(Error::Unsupported);
        }
        if attempt["attemptId"] != attempt_id
            || attempt["turnId"] != association["turnId"]
            || attempt["conversationId"] != row["request"]["recipientId"]
        {
            return Err(refusal());
        }
        let queued = self.routes.command("turn.attempt.dispatch_worker", object(json!({
            "user_id":self.principal.owner, "attempt_id":attempt_id,
            "principal":{
                "kind":"user", "subject_id":self.principal.owner.to_string(),
                "owner_user_id":self.principal.owner,"tenant_id":self.principal.tenant,"scopes":[],
            },
            "project_assignment":row["id"],
        })), Some(format!("project-consultation-queue:{attempt_id}"))).await?;
        if queued["attempt"]["attemptId"] != attempt_id || queued["attempt"]["taskId"] != task_id {
            return Err(refusal());
        }
        Ok(())
    }

    async fn apply(&self, row: &Value, plan: RetryPlan) -> Result<(&'static str, Value), Error> {
        let mut view = row.clone();
        let association = match plan {
            RetryPlan::Deferred => return Ok(("deferred", view)),
            RetryPlan::Existing(association) => association,
            RetryPlan::Admit(draft) => {
                let payload = draft.native_birth_payload().ok_or(Error::Unsupported)?;
                let id = row["id"]
                    .as_str()
                    .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
                let birth_command = format!(
                    "project-consultation-birth:{id}:{}:{}",
                    draft.assignment_record_version(),
                    draft.recipient_revision()
                );
                match self
                    .routes
                    .command("turn.create_pair", object(payload), Some(birth_command))
                    .await
                {
                    Ok(response) if response["aborted"] == true => return Ok(("aborted", view)),
                    Ok(response) => response["projectExecution"].clone(),
                    Err(error) if error.http_status() == StatusCode::CONFLICT => {
                        // Another retry may have finished atomic birth after our read.
                        let current = self.active_document("assignments", id).await?.into_record();
                        self.require_owner(&current)?;
                        if current["request"] != row["request"] || current["grant"] != row["grant"]
                        {
                            return Err(Error::Refused(RetryRefusal::InvalidRecord));
                        }
                        let execution = current["execution"].clone();
                        if execution.is_null() {
                            return Ok(("deferred", current));
                        }
                        view = current;
                        execution
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        self.enqueue(&view, &association).await?;
        view["execution"] = association;
        Ok(("accepted", view))
    }

    async fn execution(
        &self,
        row: &Value,
        include_config: bool,
    ) -> Result<Option<(Value, Value)>, Error> {
        self.read_execution(row, include_config, ExecutionProjection::Full)
            .await
    }

    async fn read_execution(
        &self,
        row: &Value,
        include_config: bool,
        projection: ExecutionProjection,
    ) -> Result<Option<(Value, Value)>, Error> {
        let association = &row["execution"];
        if association.is_null() {
            return Ok(None);
        }
        let recipient = row["request"]["recipientId"]
            .as_str()
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
        let attempt_query = object(json!({
            "user_id":self.principal.owner,"attempt_id":association["attemptId"],
            "include_execution_config":include_config,
        }));
        let mut turn_query = object(json!({
            "user_id":self.principal.owner,"conversation_id":recipient,"turn_id":association["turnId"],
        }));
        if !matches!(projection, ExecutionProjection::Full) {
            turn_query.insert("include_projection".into(), false.into());
        }
        if let ExecutionProjection::Preview(chars) = projection {
            turn_query.insert("content_preview_chars".into(), chars.into());
        }
        let (attempt, turn) = tokio::try_join!(
            self.routes.query("turn.attempt.get", attempt_query),
            self.routes.query("turn.get", turn_query),
        )?;
        if attempt.is_null() || turn.is_null() {
            return Ok(None);
        }
        svc_validate_bound_exec(&turn, &attempt, association, recipient)
            .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))?;
        Ok(Some((attempt, turn)))
    }

    async fn assignment_view(&self, row: &Value) -> Result<Value, Error> {
        let Some((attempt, turn)) = self.execution(row, false).await? else {
            return Ok(assignment_view(row, &Value::Null));
        };
        let execution = execution_view(&attempt, &turn);
        publication::view(self, row, &attempt, &execution).await
    }

    async fn review(&self, id: &str, input: &Map<String, Value>) -> Result<Value, Error> {
        let expected_revision = positive_revision(&input["expectedRevision"])?;
        let result_revision = positive_revision(&input["resultRevision"])?;
        let decision = input["decision"]
            .as_str()
            .filter(|decision| matches!(*decision, "accept" | "reject" | "rework"))
            .ok_or(Error::InvalidInput)?;
        let note = input["note"]
            .as_str()
            .filter(|note| note.chars().count() <= 2048)
            .ok_or(Error::InvalidInput)?;
        let document = self.active_document("assignments", id).await?;
        let row = document.record();
        self.require_owner(row)?;
        if row["grant"]["revoked"] != false {
            return Err(Error::Refused(RetryRefusal::Revoked));
        }
        if row["grant"]["revision"] != expected_revision {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        let Some((attempt, turn)) = self.execution(row, true).await? else {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        };
        let files = row["request"]["profile"]["mode"] == "files"
            && publication::attempt_is_scoped(self, row, &attempt);
        if !files
            && (!supported_request(row, false)
                || !attempt["config"]["_projectConsultationV1"].is_string())
        {
            return Err(Error::Unsupported);
        }
        let execution = execution_view(&attempt, &turn);
        tofu_project::deep_retire_part4::pd_svc_check_review_precheck(
            &execution,
            &json!(result_revision),
        )
        .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))?;
        if turn["currentAttemptId"] != attempt["attemptId"] {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        let updated =
            repo_record_review_apply(row, decision, note, result_revision, expected_revision)
                .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))?;
        if &updated != row {
            let witness = json!({
                "conversation_id":turn["conversationId"],"turn_id":turn["turnId"],
                "attempt_id":turn["currentAttemptId"],"projection_revision":turn["projectionRevision"],
                "status":turn["status"],
            });
            self.commit_assignment(document, &updated, &[witness])
                .await?;
        }
        publication::view(self, &updated, &attempt, &execution).await
    }

    async fn commit_assignment(
        &self,
        mut document: DispatchDocument,
        updated: &Value,
        witnesses: &[Value],
    ) -> Result<(), Error> {
        let version = document.version;
        *document.record_mut() = updated.clone();
        let payload = json!({
            "user_id":self.principal.owner,"project_path":self.project,"turn_witnesses":witnesses,
            "changes":[{"collection":"assignments","id":document.storage_id,"expected_version":version,"value":document.stored_value()}],
        });
        let digest = Sha256::digest(payload.to_string().as_bytes());
        let receipt = self
            .routes
            .command(
                "project.dispatch.commit",
                object(payload),
                Some(format!("project-assignment-update:{digest:x}")),
            )
            .await?;
        if receipt["version"].as_u64() != version.checked_add(1) {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        Ok(())
    }

    async fn revoke(&self, id: &str, expected_revision: i64) -> Result<Value, Error> {
        let document = self.active_document("assignments", id).await?;
        let mut row = document.record().clone();
        self.require_owner(&row)?;
        let unstarted_file_grant = row["request"]["profile"]["mode"] == "files"
            && row["request"]["projectPath"] == self.project
            && [
                "execution",
                "review",
                "publication",
                "settledModelUsage",
                "settledToolUsage",
            ]
            .iter()
            .all(|field| row[*field].is_null())
            && ["modelAttempts", "toolAttempts"].iter().all(|field| {
                row.get(*field)
                    .is_none_or(|attempts| attempts.as_array().is_some_and(Vec::is_empty))
            });
        if !supported_request(&row, true) && !unstarted_file_grant {
            return Err(Error::Unsupported);
        }
        let next_revision = expected_revision
            .checked_add(1)
            .ok_or(Error::InvalidInput)?;
        let grant = &row["grant"];
        match (grant["revision"].as_i64(), grant["revoked"].as_bool()) {
            (Some(revision), Some(true)) if revision == next_revision => {}
            (Some(revision), Some(false)) if revision == expected_revision => {
                row["grant"]["revision"] = json!(next_revision);
                row["grant"]["revoked"] = json!(true);
                self.commit_assignment(document, &row, &[]).await?;
            }
            _ => return Err(Error::Refused(RetryRefusal::InvalidRecord)),
        }
        if let Some((attempt, turn)) = self.execution(&row, true).await? {
            let task_id = format!(
                "conversation-attempt:{}",
                attempt["attemptId"]
                    .as_str()
                    .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?
            );
            if (attempt["config"]["_projectConsultationV1"].is_string()
                || attempt["config"][tofu_contracts::project_file_grant::MARKER].is_string())
                && attempt["taskId"] == task_id
                && matches!(attempt["status"].as_str(), Some("pending" | "running"))
            {
                let now = now_millis();
                let cancellation = self
                    .routes
                    .command(
                        "worker_job.request_cancel",
                        object(json!({
                            "task_id":task_id,"user_id":self.principal.owner,"now_ms":now,
                            "reason":"project_assignment_revoked",
                        })),
                        Some(format!(
                            "project-assignment-revoke:{id}:{next_revision}:{now}"
                        )),
                    )
                    .await;
                if let Err(error) = cancellation {
                    if error.http_status() != StatusCode::NOT_FOUND {
                        return Err(error.into());
                    }
                }
            }
            return Ok(assignment_view(&row, &execution_view(&attempt, &turn)));
        }
        Ok(assignment_view(&row, &Value::Null))
    }

    async fn assignment(&self, id: &str) -> Result<Value, Error> {
        let document = self.active_document("assignments", id).await?;
        self.require_owner(document.record())?;
        if (document.is_segmented() && !self.segmented_grants) || !self.supports(document.record())
        {
            return Err(Error::Unsupported);
        }
        let binding = self
            .record("project.coordination.binding.v1", &self.project)
            .await?;
        let candidate = self
            .candidate(id, document.record(), document.version, &binding)
            .await?;
        let plan = plan_assignment_retry(
            self.principal,
            &self.project,
            &candidate.witness(self, &binding),
        )
        .map_err(Error::Refused)?;
        let (status, row) = self.apply(&candidate.row, plan).await?;
        let mut result = self.assignment_view(&row).await?;
        result["dispatch"] = json!(status);
        if !candidate.dependencies.is_empty() {
            result["dependencyStates"] = json!(candidate.dependencies);
        }
        Ok(result)
    }

    async fn batch(&self, id: &str) -> Result<Value, Error> {
        let document = self.active_document("batches", id).await?;
        let manifest = document.record();
        let members = manifest["assignmentIds"]
            .as_array()
            .filter(|members| {
                (1..=tofu_project::dispatch_retry::MAX_BATCH_ASSIGNMENTS).contains(&members.len())
            })
            .ok_or(Error::Refused(RetryRefusal::ManifestChanged))?;
        let binding = self
            .record("project.coordination.binding.v1", &self.project)
            .await?;
        let mut candidates = Vec::with_capacity(members.len());
        for member in members {
            let id = identity(member).map_err(|_| Error::Refused(RetryRefusal::ManifestChanged))?;
            let child = self.active_document("assignments", id).await?;
            if child.is_segmented() && !self.segmented_grants {
                return Err(Error::Unsupported);
            }
            candidates.push(
                self.candidate(id, child.record(), child.version, &binding)
                    .await?,
            );
        }
        let witnesses = candidates
            .iter()
            .map(|row| row.witness(self, &binding))
            .collect::<Vec<_>>();
        let plans = plan_batch_retry(self.principal, &self.project, id, manifest, &witnesses)
            .map_err(Error::Refused)?;
        if candidates.iter().all(|child| !self.supports(&child.row)) {
            return Err(Error::Unsupported);
        }
        let mut assignments = Vec::with_capacity(members.len());
        let mut dispatches = Vec::with_capacity(members.len());
        for (child, plan) in candidates.iter().zip(plans) {
            let outcome = if self.supports(&child.row) {
                match plan {
                    Ok(plan) => self.apply(&child.row, plan).await,
                    Err(refusal) => Err(Error::Refused(refusal)),
                }
            } else {
                Err(Error::Unsupported)
            };
            let (status, reason, row) = match outcome {
                Ok((status, row)) => (status, "", row),
                Err(error) => {
                    let (status, reason) = error.child_status();
                    (status, reason, child.row.clone())
                }
            };
            match self.assignment_view(&row).await {
                Ok(mut view) => {
                    if !child.dependencies.is_empty() {
                        view["dependencyStates"] = json!(child.dependencies);
                    }
                    assignments.push(view);
                    dispatches
                        .push(json!({"assignmentId":child.id,"status":status,"reason":reason}));
                }
                Err(_) => {
                    assignments.push(assignment_view(&row, &Value::Null));
                    dispatches.push(json!({"assignmentId":child.id,"status":"unknown","reason":"dispatch_unconfirmed"}));
                }
            }
        }
        Ok(
            json!({"batchId":id,"request":manifest["request"],"assignments":assignments,"dispatches":dispatches}),
        )
    }
}

fn assignment_view(row: &Value, execution: &Value) -> Value {
    svc_build_view(row, execution, &Value::Null, None, None, false, false)
}

fn execution_view(attempt: &Value, turn: &Value) -> Value {
    json!({
        "turnId":turn["turnId"],"attemptId":attempt["attemptId"],
        "taskId":attempt["taskId"].as_str().unwrap_or(""),
        "status":cont_execution_status(attempt, turn, "lead_hold"),
        "resultRevision":result_revision(turn),"result":svc_project_result(&turn["projection"], false, None),
    })
}

fn context<'a>(
    routes: &'a NativeRoutes,
    auth: &'a AuthContext,
    input: &Map<String, Value>,
) -> Result<Dispatch<'a>, Error> {
    let raw_path = input["projectPath"]
        .as_str()
        .filter(|text| !text.trim().is_empty() && !text.contains('\0'))
        .ok_or(Error::InvalidInput)?;
    Ok(Dispatch {
        routes,
        project: expand_user_abs(raw_path).to_string_lossy().into_owned(),
        principal: RetryPrincipal {
            owner: auth
                .owner_user_id
                .ok_or(Error::Refused(RetryRefusal::Forbidden))?,
            tenant: auth.tenant_id.as_deref(),
            human: true,
            chat_scope: auth.has_scope("chat"),
        },
        now: now_seconds(),
        text_dependencies: false,
        linked_rework: false,
        segmented_grants: false,
        file_grants: false,
        file_dependencies: false,
    })
}

fn positive_revision(value: &Value) -> Result<i64, Error> {
    value
        .as_i64()
        .filter(|revision| *revision > 0)
        .ok_or(Error::InvalidInput)
}

pub(super) async fn review(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    input: &Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let id = identity(&input["assignmentId"])?;
        let context = context(routes, auth, input)?;
        context.ensure_legacy_cutover().await?;
        context.review(id, input).await
    }
    .await;
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}

pub(super) async fn revoke(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    input: &Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let id = identity(&input["assignmentId"])?;
        let expected = positive_revision(&input["expectedRevision"])?;
        let context = context(routes, auth, input)?;
        context.ensure_legacy_cutover().await?;
        context.revoke(id, expected).await
    }
    .await;
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    input: &Map<String, Value>,
    id_field: &str,
    batch: bool,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let id = identity(&input[id_field])?;
        let context = available_context(routes, auth, input).await?;
        context.ensure_legacy_cutover().await?;
        if batch {
            context.batch(id).await
        } else {
            context.assignment(id).await
        }
    }
    .await;
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}

async fn available_context<'a>(
    routes: &'a NativeRoutes,
    auth: &'a AuthContext,
    input: &Map<String, Value>,
) -> Result<Dispatch<'a>, Error> {
    let mut context = context(routes, auth, input)?;
    let capability = routes.query("system.schema_version", Map::new()).await?;
    if capability["projectConsultationDispatch"] != 1
        || (capability["projectConsultationOwnerOnly"] == true && auth.tenant_id.is_some())
    {
        return Err(Error::Unsupported);
    }
    context.text_dependencies = capability["projectConsultationTextDependencies"] == 1;
    context.linked_rework = capability[LINKED_REWORK_CAPABILITY] == 1;
    context.segmented_grants = capability[SEGMENTED_GRANTS_CAPABILITY] == 1;
    context.file_grants = capability["projectFileGrantDispatch"] == 1 && auth.tenant_id.is_none();
    context.file_dependencies =
        capability["projectFileGrantDependencies"] == 1 && auth.tenant_id.is_none();
    Ok(context)
}
