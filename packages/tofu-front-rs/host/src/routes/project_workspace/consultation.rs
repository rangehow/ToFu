//! Public dispatch for existing, finite tool-free project consultation grants.

mod admission;
mod history;
mod migration;
pub(super) mod publication;
pub(super) mod responsibility;
pub(super) mod scope_change;
pub(in crate::routes) use history::{
    read_assignment_history, read_batch_receipt, read_router_worker_summary,
};

const EXTENDED_DISPATCH_MARKER: &str = "_projectExtendedDispatchV1";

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

fn is_extended_request(request: &Value) -> bool {
    matches!(
        request["profile"]["mode"].as_str(),
        Some("project" | "coordinator")
    ) || !request["delegation"].is_null()
        || !request["coordinatorWake"].is_null()
        || request
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        || request
            .get("acceptance")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        || ["steerId", "ownerDelegation", "guidanceId"]
            .iter()
            .any(|field| {
                request["authorizationSource"]
                    .get(*field)
                    .is_some_and(|value| !value.is_null())
            })
}

fn extended_text(value: &Value, limit: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= limit)
}

fn extended_fields(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.keys().all(|k| allowed.contains(&k.as_str())))
}

fn valid_extended_budget(budget: &Value) -> bool {
    extended_fields(budget, &["maxTokens", "maxModelRequests", "deadline"])
        && ["maxTokens", "maxModelRequests"].iter().all(|key| {
            budget[*key]
                .as_u64()
                .is_some_and(|v| (1..=i32::MAX as u64).contains(&v))
        })
        && budget["deadline"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && v > 0.0)
}

fn valid_string_list(value: Option<&Value>, max_items: usize, max_len: usize) -> bool {
    let Some(val) = value else {
        return true;
    };
    if val.is_null() {
        return true;
    }
    val.as_array().is_some_and(|arr| {
        arr.len() <= max_items && arr.iter().all(|item| extended_text(item, max_len))
    })
}

fn validate_extended_request(row: &Value, project: &str) -> Result<(), Error> {
    let request = &row["request"];
    let id = row["id"].as_str().unwrap_or_default();
    if request["projectPath"] != project {
        return Err(Error::InvalidInput);
    }
    let source = &request["authorizationSource"];
    if !extended_fields(
        source,
        &[
            "conversationId",
            "turnId",
            "projectionRevision",
            "steerId",
            "ownerDelegation",
            "guidanceId",
        ],
    ) || !extended_text(&source["turnId"], 128)
        || source["conversationId"] != request["coordinatorId"]
        || source["projectionRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
        || !extended_text(&request["coordinatorId"], 256)
        || !extended_text(&request["recipientId"], 256)
        || !extended_text(&request["model"], 256)
        || !extended_text(&request["brief"], 65_536)
        || !valid_extended_budget(&request["budget"])
    {
        return Err(Error::InvalidInput);
    }
    let is_coordinator_target = request["profile"]["mode"].as_str() == Some("coordinator")
        || !request["coordinatorWake"].is_null();
    if !is_coordinator_target && request["recipientId"] == request["coordinatorId"] {
        return Err(Error::InvalidInput);
    }
    if dependency_references(request, id).is_none() || rework_reference(request, id).is_err() {
        return Err(Error::InvalidInput);
    }
    let profile = &request["profile"];
    if !profile.is_null() {
        let Some(pobj) = profile.as_object() else {
            return Err(Error::InvalidInput);
        };
        match pobj.get("mode").and_then(Value::as_str) {
            Some("consult") => {
                if !tool_free_consultation_profile(profile) {
                    return Err(Error::InvalidInput);
                }
            }
            Some("files") => {
                if tofu_project::dispatch_core::scope_validate_profile_rules(profile).is_err() {
                    return Err(Error::InvalidInput);
                }
            }
            Some("project" | "coordinator") => {
                if !valid_string_list(pobj.get("tools"), 1024, 256)
                    || !valid_string_list(pobj.get("readPaths"), 32, 1024)
                    || !valid_string_list(pobj.get("writePaths"), 32, 1024)
                    || !valid_string_list(pobj.get("mcpServers"), 1024, 256)
                    || pobj
                        .get("maxToolCalls")
                        .is_some_and(|v| v.as_u64().is_none_or(|n| n > i32::MAX as u64))
                {
                    return Err(Error::InvalidInput);
                }
            }
            _ => return Err(Error::InvalidInput),
        }
    }
    if let Some(delegation) = request.get("delegation").filter(|v| !v.is_null()) {
        if !delegation.is_object() {
            return Err(Error::InvalidInput);
        }
    }
    if let Some(wake) = request.get("coordinatorWake").filter(|v| !v.is_null()) {
        if !wake.is_object() {
            return Err(Error::InvalidInput);
        }
    }
    for list_field in ["attachments", "acceptance"] {
        if let Some(val) = request.get(list_field).filter(|v| !v.is_null()) {
            if !val.as_array().is_some_and(|arr| arr.len() <= 32) {
                return Err(Error::InvalidInput);
            }
        }
    }
    for opt_str in ["steerId", "guidanceId"] {
        if let Some(val) = source.get(opt_str).filter(|v| !v.is_null()) {
            if !extended_text(val, 256) {
                return Err(Error::InvalidInput);
            }
        }
    }
    if let Some(val) = source.get("ownerDelegation").filter(|v| !v.is_null()) {
        if !val.is_object() && !val.is_boolean() && !extended_text(val, 256) {
            return Err(Error::InvalidInput);
        }
    }
    Ok(())
}

fn build_extended_prompt(request: &Value) -> String {
    let brief = request["brief"].as_str().unwrap_or_default().trim();
    let mut prompt = brief.to_owned();
    if let Some(acceptance) = request.get("acceptance").and_then(Value::as_array) {
        let items: Vec<String> = acceptance
            .iter()
            .filter_map(|item| {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s.to_owned())
                } else {
                    item.as_object()
                        .and_then(|o| {
                            o.get("description")
                                .or_else(|| o.get("criterion"))
                                .or_else(|| o.get("text"))
                                .and_then(Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                }
            })
            .collect();
        if !items.is_empty() {
            prompt.push_str("\n\nAcceptance criteria:\n");
            for item in items {
                prompt.push_str("- ");
                prompt.push_str(&item);
                prompt.push('\n');
            }
        }
    }
    prompt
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
        let extended = is_extended_request(&row["request"])
            && attempt["config"][EXTENDED_DISPATCH_MARKER].is_string();
        if !files
            && !extended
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
        if !supported_request(&row, true)
            && !unstarted_file_grant
            && !is_extended_request(&row["request"])
        {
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
                || attempt["config"][tofu_contracts::project_file_grant::MARKER].is_string()
                || attempt["config"][EXTENDED_DISPATCH_MARKER].is_string())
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

    async fn validate_extended_participants(
        &self,
        row: &Value,
        binding: &Value,
    ) -> Result<(Conversation, Conversation, Value), Error> {
        let owner_matches = binding
            .get("user_id")
            .is_none_or(|user| user == self.principal.owner)
            && binding
                .get("owner")
                .is_none_or(|owner| owner == self.principal.owner);
        if binding.is_null()
            || !owner_matches
            || binding["projectPath"] != self.project
            || binding["availability"] != "available"
            || binding["conversationId"] != row["request"]["coordinatorId"]
        {
            return Err(Error::Refused(RetryRefusal::BindingChanged));
        }
        let coordinator_id = row["request"]["coordinatorId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
        let recipient_id = row["request"]["recipientId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
        let coordinator = self.conversation(coordinator_id).await?;
        let recipient = if recipient_id == coordinator_id {
            Conversation {
                id: coordinator.id.clone(),
                metadata: coordinator.metadata.clone(),
                stop: coordinator.stop,
            }
        } else {
            self.conversation(recipient_id).await?
        };
        for participant in [&coordinator, &recipient] {
            let meta = &participant.metadata;
            if !meta.is_object()
                || meta["settings"]["projectPath"] != self.project
                || [meta, &meta["settings"]]
                    .iter()
                    .any(|entry| entry["archived"] == true || entry["readOnly"] == true)
            {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
        }
        if let Some(created) = row["grant"]["createdAt"].as_f64() {
            if [coordinator.stop, recipient.stop]
                .into_iter()
                .flatten()
                .any(|stop| stop >= created)
            {
                return Err(Error::Refused(RetryRefusal::Stopped));
            }
        }
        if row["request"]["budget"]["deadline"]
            .as_f64()
            .is_none_or(|deadline| deadline <= self.now)
        {
            return Err(Error::Refused(RetryRefusal::Expired));
        }
        let source_turn = self
            .routes
            .query(
                "turn.get",
                object(json!({
                    "conversation_id": coordinator.id,
                    "user_id": self.principal.owner,
                    "turn_id": row["request"]["authorizationSource"]["turnId"],
                    "include_projection": false,
                })),
            )
            .await?;
        if !source_turn.is_object()
            || source_turn["turnId"] != row["request"]["authorizationSource"]["turnId"]
        {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        let req_rev = row["request"]["authorizationSource"]["projectionRevision"]
            .as_u64()
            .unwrap_or(0);
        let cur_rev = source_turn["projectionRevision"].as_u64().unwrap_or(0);
        if cur_rev < req_rev {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        Ok((coordinator, recipient, source_turn))
    }

    async fn authorize_extended_row(&self, row: &Value) -> Result<(), Error> {
        let id = identity(&row["id"])?;
        for _ in 0..admission::CAS_ATTEMPTS {
            if let Some(stored) = self.dispatch_document("assignments", id).await? {
                let existing = stored.record();
                self.require_owner(existing)?;
                if existing["request"] != row["request"] {
                    return Err(Error::Refused(RetryRefusal::InvalidRecord));
                }
                if stored.is_segmented() {
                    let head = self.document("head", "root").await?;
                    if !segmented_ready(&head["value"]) {
                        return Err(Error::Unsupported);
                    }
                }
                return Ok(());
            }
            let (version, mut head) = self.grant_head().await?;
            let (binding_version, binding) = self.coordination_binding(&self.project).await?;
            let mut to_commit = row.clone();
            to_commit["grant"]["bindingRevision"] = binding["revision"].clone();
            let (_coord, _recip, source_turn) = self
                .validate_extended_participants(&to_commit, &binding)
                .await?;
            let dependencies = self.dependency_states(&to_commit, &binding).await?;
            if dependencies
                .iter()
                .any(|entry| matches!(entry["status"].as_str(), Some("invalid" | "unknown")))
            {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
            let mut verify_linked_rework = false;
            if let Some(reference) =
                rework_reference(&to_commit["request"], id).map_err(|_| Error::InvalidInput)?
            {
                verify_linked_rework = true;
                if !dependencies
                    .iter()
                    .any(|state| &state["reference"] == reference && state["status"] == "ready")
                {
                    return Err(Error::Refused(RetryRefusal::InvalidRecord));
                }
            }
            if self.coordination_binding(&self.project).await? != (binding_version, binding) {
                return Err(Error::Refused(RetryRefusal::BindingChanged));
            }
            let source_witness = json!({
                "conversation_id": source_turn["conversationId"],
                "turn_id": source_turn["turnId"],
                "attempt_id": source_turn["currentAttemptId"].as_str().unwrap_or(""),
                "projection_revision": source_turn["projectionRevision"],
                "status": source_turn["status"],
            });
            let changes = admission::append_document(&mut head, "assignments", to_commit)?;
            let mut payload = json!({
                "user_id": self.principal.owner,
                "project_path": self.project,
                "expected_revision": version,
                "head": head,
                "turn_witnesses": [source_witness],
                "changes": changes,
                "coordination_binding_version": binding_version,
            });
            if verify_linked_rework {
                payload["verify_linked_rework"] = Value::Bool(true);
            }
            let digest = Sha256::digest(payload.to_string().as_bytes());
            match self
                .routes
                .command(
                    "project.dispatch.commit",
                    object(payload),
                    Some(format!("project-grant:{digest:x}")),
                )
                .await
            {
                Ok(receipt) if receipt["version"].as_u64() == version.checked_add(1) => {
                    return Ok(());
                }
                Ok(_) => return Err(Error::Refused(RetryRefusal::InvalidRecord)),
                Err(error) if error.http_status() == StatusCode::CONFLICT => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(stored) = self.dispatch_document("assignments", id).await? {
            let existing = stored.record();
            self.require_owner(existing)?;
            if existing["request"] == row["request"] {
                return Ok(());
            }
        }
        Err(Error::Refused(RetryRefusal::InvalidRecord))
    }

    async fn dispatch_extended_assignment(
        &self,
        id: &str,
        auth: Option<&AuthContext>,
    ) -> Result<Value, Error> {
        let document = self.active_document("assignments", id).await?;
        let row = document.record().clone();
        self.require_owner(&row)?;
        if document.is_segmented() && !self.segmented_grants {
            return Err(Error::Unsupported);
        }
        if row["grant"]["revoked"] != false {
            return Err(Error::Refused(RetryRefusal::Revoked));
        }
        let binding = self
            .record("project.coordination.binding.v1", &self.project)
            .await?;
        let (_coordinator, recipient, _source_turn) =
            self.validate_extended_participants(&row, &binding).await?;
        let dependencies = self.dependency_states(&row, &binding).await?;
        if dependencies
            .iter()
            .any(|entry| matches!(entry["status"].as_str(), Some("invalid" | "unknown")))
        {
            return Err(Error::Refused(RetryRefusal::InvalidRecord));
        }
        if dependencies
            .iter()
            .any(|entry| entry["status"].as_str() != Some("ready"))
        {
            let mut result = self.assignment_view(&row).await?;
            result["dispatch"] = json!("deferred");
            if !dependencies.is_empty() {
                result["dependencyStates"] = json!(dependencies);
            }
            return Ok(result);
        }

        if !row["execution"].is_null() {
            let mut result = self.assignment_view(&row).await?;
            result["dispatch"] = json!("accepted");
            if !dependencies.is_empty() {
                result["dependencyStates"] = json!(dependencies);
            }
            return Ok(result);
        }

        let request = &row["request"];
        let grant_rev = row["grant"]["revision"].as_i64().unwrap_or(1);
        let subject = row["grant"]["subject"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("user:{}", self.principal.owner));
        let scopes: Vec<String> = auth
            .map(|ctx| ctx.scopes.iter().cloned().collect())
            .unwrap_or_default();
        let mode = request["profile"]["mode"].as_str().unwrap_or("project");
        let session_role = if mode == "coordinator" || !request["coordinatorWake"].is_null() {
            "project_coordinator_l1"
        } else {
            "task_worker_l2"
        };
        let mut config = Map::new();
        config.insert("model".to_owned(), request["model"].clone());
        config.insert(
            "projectPath".to_owned(),
            Value::String(self.project.clone()),
        );
        config.insert("sessionRole".to_owned(), json!(session_role));
        config.insert(EXTENDED_DISPATCH_MARKER.to_owned(), json!(id));
        config.insert(
            "_projectDispatchAdmission".to_owned(),
            json!({
                "version": 1,
                "owner": self.principal.owner,
                "tenant": self.principal.tenant,
                "projectPath": self.project,
                "assignmentId": id,
                "revision": grant_rev,
                "recipientId": recipient.id,
            }),
        );
        for key in [
            "profile",
            "budget",
            "delegation",
            "coordinatorWake",
            "attachments",
            "acceptance",
            "authorizationSource",
            "boardTaskKeys",
        ] {
            if let Some(val) = request.get(key).filter(|v| !v.is_null()) {
                config.insert(key.to_owned(), val.clone());
            }
        }
        let command_id = format!("project-dispatch:{id}:r{grant_rev}");
        let mut turn_payload = Map::new();
        turn_payload.insert("user_id".to_owned(), json!(self.principal.owner));
        turn_payload.insert("conversation_id".to_owned(), json!(recipient.id));
        turn_payload.insert("command_id".to_owned(), json!(command_id));
        turn_payload.insert("lane_id".to_owned(), json!("main"));
        turn_payload.insert("input_actor".to_owned(), json!("virtual_user"));
        turn_payload.insert("input_kind".to_owned(), json!("input"));
        turn_payload.insert("output_actor".to_owned(), json!("assistant"));
        turn_payload.insert("kind".to_owned(), json!("reply"));
        if let Some(rev) = recipient.metadata["rev"].as_i64() {
            turn_payload.insert("expected_conversation_revision".to_owned(), json!(rev));
        }
        turn_payload.insert("require_lane_idle".to_owned(), json!(true));
        turn_payload.insert("reject_if_human_queued".to_owned(), json!(true));
        turn_payload.insert("dispatch_worker".to_owned(), json!(true));
        turn_payload.insert("dispatch_mode".to_owned(), json!("conversation_executor"));
        turn_payload.insert(
            "dispatch_principal".to_owned(),
            json!({
                "kind": "user",
                "subject_id": subject,
                "owner_user_id": self.principal.owner,
                "tenant_id": self.principal.tenant,
                "scopes": scopes,
            }),
        );
        turn_payload.insert(
            "input_projection".to_owned(),
            json!({
                "role": "user",
                "content": build_extended_prompt(request),
                "timestamp": now_millis(),
                "_msgId": command_id,
            }),
        );
        turn_payload.insert("config".to_owned(), Value::Object(config));

        let birth_cmd = format!(
            "project-extended-birth:{id}:{}:{}",
            document.version,
            recipient.metadata["rev"].as_i64().unwrap_or(0)
        );
        let created = match self
            .routes
            .command("turn.create_pair", turn_payload, Some(birth_cmd))
            .await
        {
            Ok(response) if response["aborted"] == true => {
                let mut result = self.assignment_view(&row).await?;
                result["dispatch"] = json!("aborted");
                if !dependencies.is_empty() {
                    result["dependencyStates"] = json!(dependencies);
                }
                return Ok(result);
            }
            Ok(response) => response,
            Err(error) if error.http_status() == StatusCode::CONFLICT => {
                let current = self.active_document("assignments", id).await?.into_record();
                self.require_owner(&current)?;
                let status = if current["execution"].is_null() {
                    "deferred"
                } else {
                    "accepted"
                };
                let mut result = self.assignment_view(&current).await?;
                result["dispatch"] = json!(status);
                if !dependencies.is_empty() {
                    result["dependencyStates"] = json!(dependencies);
                }
                return Ok(result);
            }
            Err(error) => return Err(error.into()),
        };

        let turn_id = created["turn"]["turnId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
        let attempt_id = created["attempt"]["attemptId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;

        let mut updated = row.clone();
        updated["execution"] = json!({
            "turnId": turn_id,
            "attemptId": attempt_id,
        });
        let final_row = match self.commit_assignment(document, &updated, &[]).await {
            Ok(()) => updated,
            Err(Error::Storage(error)) if error.http_status() == StatusCode::CONFLICT => {
                let current = self.active_document("assignments", id).await?.into_record();
                self.require_owner(&current)?;
                if current["execution"].is_null() {
                    updated
                } else {
                    current
                }
            }
            Err(error) => return Err(error),
        };
        let mut result = self.assignment_view(&final_row).await?;
        result["dispatch"] = json!("accepted");
        if !dependencies.is_empty() {
            result["dependencyStates"] = json!(dependencies);
        }
        Ok(result)
    }

    async fn assignment(&self, id: &str) -> Result<Value, Error> {
        let document = self.active_document("assignments", id).await?;
        self.require_owner(document.record())?;
        if is_extended_request(&document.record()["request"]) {
            return self.dispatch_extended_assignment(id, None).await;
        }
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

pub(in crate::routes::project_workspace) async fn authorize(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    input: Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let batch = path.ends_with("/batches");
    let request_val = Value::Object(input.clone());
    if !batch && is_extended_request(&request_val) {
        let result = async {
            let command = admission::request_command(headers)?;
            let dispatch = available_context(routes, auth, &input).await?;
            if !dispatch.segmented_grants {
                return Err(Error::Unsupported);
            }
            let key = dispatch.history_key();
            let id = tofu_project::dispatch_repo_core::repo_command_identity(
                tofu_contracts::project_dispatch::LEGACY_NAMESPACE,
                &key,
                command,
            )
            .map_err(|_| Error::InvalidInput)?;
            let subject = if auth.account_user_id.is_empty() {
                format!("user:{}", dispatch.principal.owner)
            } else {
                auth.account_user_id.clone()
            };
            let row = json!({
                "id": id,
                "request": request_val,
                "execution": null,
                "review": null,
                "modelAttempts": [],
                "grant": {
                    "owner": dispatch.principal.owner,
                    "tenant": dispatch.principal.tenant,
                    "subject": subject,
                    "revision": 1,
                    "lifecycleVersion": 1,
                    "revoked": false,
                    "createdAt": dispatch.now,
                },
            });
            validate_extended_request(&row, &dispatch.project)?;
            dispatch.ensure_legacy_cutover().await?;
            dispatch.authorize_extended_row(&row).await?;
            dispatch.dispatch_extended_assignment(&id, Some(auth)).await
        }
        .await;
        return match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => error.problem(method, path, request_id),
        };
    }
    admission::authorize(routes, method, path, headers, auth, input, request_id).await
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
