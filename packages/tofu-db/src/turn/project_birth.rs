//! Atomic draft birth for an existing finite, tool-free project consultation.

use super::*;
use crate::generated_project_dispatch_storage as contract;
use crate::versioned_document::{self, PutRequest};
use tofu_contracts::project_dispatch::{
    dependency_evidence_consumed, dependency_states_permit, segmented_ready,
    tool_free_consultation_profile, DependencyScope, DispatchDocument, ProjectDependency,
    ProjectDependencyGraph, LINKED_REWORK_CONFIG,
};
use tofu_contracts::project_file_grant::{FileGrantLimits, MARKER as FILE_GRANT};

pub(crate) const MODE: &str = "project_dispatch_birth_v1";
const BINDINGS: &str = "project.coordination.binding.v1";
const STOP_RECORDS: [&str; 2] = ["project.dispatch.stop.v1", "conversation.pending_abort.v1"];
const ADMISSION: &str = "_projectDispatchAdmission";
pub(crate) const CONSULTATION: &str = "_projectConsultationV1";

#[path = "project_birth/model_settlement.rs"]
mod model_settlement;
pub(crate) use model_settlement::settle_model_request;
#[path = "project_birth/file_effects.rs"]
mod file_effects;
pub(crate) use file_effects::apply_file_grant_effect;

fn put(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    logical_key: String,
    version: u64,
    value: &Value,
    now_ms: u64,
) -> io::Result<()> {
    let owner = transaction.owner_user_id();
    let key = versioned_document::record_key(
        transaction.tenant_id(),
        owner,
        contract::DOCUMENTS,
        &logical_key,
    )?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key,
            namespace: contract::DOCUMENTS.into(),
            logical_key,
            value_json: encode_response(value)?,
            expected_version: Some(version),
            updated_at_ms: now_ms,
        },
        owner,
        contract::DOCUMENT_BYTES,
    )?;
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct Request {
    assignment_id: String,
    project: String,
    tenant: Value,
    assignment_version: u64,
}

impl Request {
    pub(crate) fn parse(payload: &Map<String, Value>) -> Option<Self> {
        if payload.keys().any(|key| {
            !matches!(
                key.as_str(),
                "dispatch_mode"
                    | "project_birth"
                    | "user_id"
                    | "conversation_id"
                    | "command_id"
                    | "expected_conversation_revision",
            )
        }) || payload
            .get("expected_conversation_revision")
            .and_then(Value::as_u64)
            .is_none()
        {
            return None;
        }
        let body = payload.get("project_birth")?.as_object()?;
        if body.len() != 4 {
            return None;
        }
        let id = body.get("assignment_id")?.as_str()?;
        let project = body.get("project_path")?.as_str()?;
        let tenant = body.get("tenant")?;
        let assignment_version = body.get("assignment_version")?.as_u64()?;
        if id.is_empty()
            || id.len() > 256 - "project-dispatch:".len()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
            || project.trim().is_empty()
            || project.chars().count() > contract::PROJECT_PATH_CHARACTERS
            || project.contains('\0')
            || assignment_version == 0
            || !tenant.is_null()
                && !tenant
                    .as_str()
                    .is_some_and(|tenant| tenant.chars().count() <= 256)
            || payload.get("command_id")?.as_str()? != format!("project-dispatch:{id}")
        {
            return None;
        }
        Some(Self {
            assignment_id: id.to_owned(),
            project: project.to_owned(),
            tenant: tenant.clone(),
            assignment_version,
        })
    }
}

fn record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
) -> io::Result<Option<(Value, u64)>> {
    let key = versioned_document::record_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        logical_key,
    )?;
    versioned_document::get_value_with_version_bounded(
        database,
        transaction,
        &key,
        namespace,
        logical_key,
        contract::DOCUMENT_BYTES,
    )?
    .map(|(bytes, version)| {
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid_data("malformed project birth evidence"))?;
        Ok((value, version))
    })
    .transpose()
}

pub(crate) fn assignment_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project_key: &str,
    id: &str,
) -> io::Result<Option<DispatchDocument>> {
    let slot = |id| format!("{project_key}:assignments:{id}");
    let hashed = format!("{:x}", Sha256::digest(id.as_bytes()));
    let direct = record(database, transaction, contract::DOCUMENTS, &slot(id))?;
    let segmented = record(database, transaction, contract::DOCUMENTS, &slot(&hashed))?;
    let document = DispatchDocument::resolve(id, &hashed, direct, segmented)
        .map_err(|_| conflict("Project assignment identity has inconsistent storage evidence"))?;
    if document
        .as_ref()
        .is_some_and(DispatchDocument::is_segmented)
    {
        let head = record(database, transaction, contract::HEADS, project_key)?;
        if !head.as_ref().is_some_and(|(head, _)| segmented_ready(head)) {
            return Err(conflict("Project grant cutover has not finished"));
        }
    }
    Ok(document)
}

fn assigned_path(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    id: &str,
    project: &str,
) -> io::Result<bool> {
    let value =
        crate::conversation_header::get(database, transaction, id, false, 0, None, &mut || false)?;
    let Some(value) = value else { return Ok(false) };
    let conversation: Value = serde_json::from_slice(&value)
        .map_err(|_| invalid_data("malformed project participant"))?;
    let metadata = &conversation["metadata"];
    let settings = &metadata["settings"];
    Ok(settings["projectPath"] == project
        && ![metadata, settings]
            .iter()
            .any(|row| row["archived"] == true || row["readOnly"] == true))
}

pub(crate) fn participant_evidence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    participants: [&str; 2],
    project: &str,
    created: f64,
) -> io::Result<(bool, bool)> {
    let owner = transaction.owner_user_id();
    let mut valid = true;
    let mut stopped = false;
    for participant in participants {
        valid &= assigned_path(database, transaction, participant, project)?;
        let key = format!("{owner}:{:x}", Sha256::digest(participant.as_bytes()));
        for namespace in STOP_RECORDS {
            if let Some((stop, _)) = record(database, transaction, namespace, &key)? {
                if stop["owner"] != owner
                    || stop["conversationId"] != participant
                    || stop["occurredAt"]
                        .as_f64()
                        .is_none_or(|time| time >= created || time < 0.0)
                {
                    stopped = true;
                }
            }
        }
    }
    Ok((valid, stopped))
}

pub(crate) fn check_participants(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    participants: [&str; 2],
    project: &str,
    created: f64,
) -> io::Result<()> {
    match participant_evidence(database, transaction, participants, project, created)? {
        (_, true) => Err(conflict("Project participant stopped after grant")),
        (false, false) => Err(conflict("Project participant conversation changed")),
        (true, false) => Ok(()),
    }
}

pub(crate) fn verify_linked_rework(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project: &str,
    assignment: &Value,
) -> io::Result<()> {
    let owner = transaction.owner_user_id();
    if assignment["grant"]["owner"] != owner || assignment["request"]["projectPath"] != project {
        return Err(conflict("Invalid linked project rework scope"));
    }
    let key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    check_dependencies(database, transaction, assignment, &key, false)
}

fn check_dependencies(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    row: &Value,
    project_key: &str,
    born: bool,
) -> io::Result<()> {
    let unready = || conflict("Project consultation prerequisite is no longer ready");
    let request = &row["request"];
    let mut graph = ProjectDependencyGraph::new(row).ok_or_else(unready)?;
    if graph.is_empty() {
        return Ok(());
    }
    let binding = record(database, transaction, BINDINGS, project_key)?
        .ok_or_else(unready)?
        .0;
    let scope = DependencyScope {
        owner: transaction.owner_user_id(),
        tenant: &row["grant"]["tenant"],
        project: request["projectPath"].as_str().ok_or_else(unready)?,
    };
    while let Some(id) = graph.next_assignment() {
        let Some(document) = assignment_document(database, transaction, project_key, &id)? else {
            continue;
        };
        let mut node = ProjectDependency {
            assignment: document.into_record(),
            ..Default::default()
        };
        let assignment = &node.assignment;
        if let (Some(recipient), Some(coordinator), Some(created)) = (
            assignment["request"]["recipientId"].as_str(),
            assignment["request"]["coordinatorId"].as_str(),
            assignment["grant"]["createdAt"]
                .as_f64()
                .filter(|date| *date >= 0.0),
        ) {
            (node.participants_valid, node.stopped) = participant_evidence(
                database,
                transaction,
                [coordinator, recipient],
                scope.project,
                created,
            )?;
            if !born && node.participants_valid && !node.stopped {
                let receipt_key = format!("{project_key}:birth_receipts:{id}");
                let receipt = record(database, transaction, contract::DOCUMENTS, &receipt_key)?;
                let execution = receipt
                    .as_ref()
                    .map_or(&Value::Null, |(receipt, _)| &receipt["execution"]);
                if let (Some(attempt), Some(turn)) = (
                    execution["attemptId"].as_str(),
                    execution["turnId"].as_str(),
                ) {
                    if *execution != assignment["execution"] {
                        graph.add(id, node, &scope);
                        continue;
                    }
                    if let Some(bytes) =
                        attempt_get_with_config(database, transaction, attempt, true)?
                    {
                        let document: Value = serde_json::from_slice(&bytes)
                            .map_err(|_| invalid_data("Malformed prerequisite Attempt"))?;
                        let files = assignment["request"]["profile"]["mode"] == "files";
                        let marker = if files { FILE_GRANT } else { CONSULTATION };
                        if document["config"][marker] == request_fingerprint(&assignment["request"])
                        {
                            if let Some(task) = document["taskId"].as_str().filter(|_| files) {
                                node.workspace = crate::integration_workspace::owned_workspace(
                                    database,
                                    transaction,
                                    scope.owner,
                                    scope.project,
                                    task,
                                )?;
                            }
                            node.attempt = document;
                        }
                    }
                    if let Some(bytes) =
                        get_with_projection(database, transaction, recipient, turn, false, None)?
                    {
                        node.turn = serde_json::from_slice(&bytes)
                            .map_err(|_| invalid_data("Malformed prerequisite Turn"))?;
                    }
                }
            }
        }
        graph.add(id, node, &scope);
    }
    dependency_states_permit(&graph.states(&scope, &binding), born)
        .then_some(())
        .ok_or_else(unready)
}

pub(super) fn create_pair(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CreatePairRequest,
    birth: &Request,
) -> io::Result<Vec<u8>> {
    let owner = transaction.owner_user_id();
    let project_key = format!("{owner}:{:x}", Sha256::digest(birth.project.as_bytes()));
    let receipt_key = format!("{project_key}:birth_receipts:{}", birth.assignment_id);
    let identity = json!({
        "assignment_version":birth.assignment_version, "tenant":birth.tenant,
        "conversation":request.conversation_id, "conversation_revision":request.expected_conversation_revision,
    });
    if let Some((receipt, _)) = record(database, transaction, contract::DOCUMENTS, &receipt_key)? {
        if receipt["request"] != identity {
            return Err(conflict(
                "Project birth command differs from the original receipt",
            ));
        }
        return encode_response(&json!({
            "projectExecution":receipt["execution"], "_needsStart":false, "idempotentReplay":true
        }));
    }
    let mut document =
        assignment_document(database, transaction, &project_key, &birth.assignment_id)?
            .filter(|document| document.version == birth.assignment_version)
            .ok_or_else(|| conflict("Project assignment version changed"))?;
    let row = document.record();
    let grant = &row["grant"];
    let frozen = &row["request"];
    let source = &frozen["authorizationSource"];
    let file_limits = FileGrantLimits::from_request(frozen).filter(|_| birth.tenant.is_null());
    let budget = &frozen["budget"];
    let coordinator = frozen["coordinatorId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid_input("Missing Coordinator conversation"))?;
    let created = grant["createdAt"]
        .as_f64()
        .filter(|time| *time > 0.0)
        .ok_or_else(|| invalid_input("Invalid project grant date"))?;
    let deadline = budget["deadline"]
        .as_f64()
        .filter(|deadline| {
            *deadline > created && *deadline > request.committed_at_ms as f64 / 1000.0
        })
        .ok_or_else(|| conflict("Project grant expired"))?;
    let caps = ["maxTokens", "maxModelRequests"].map(|field| {
        budget[field]
            .as_u64()
            .filter(|cap| (1..=i32::MAX as u64).contains(cap))
    });
    let [Some(tokens), Some(requests)] = caps else {
        return Err(invalid_input(
            "Project birth requires finite positive budget caps",
        ));
    };
    let model = frozen["model"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_input("Missing project grant model"))?;
    let brief = frozen["brief"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_input("Missing project grant brief"))?;
    if row["id"] != birth.assignment_id
        || row.get("execution") != Some(&Value::Null)
        || grant["owner"] != owner
        || grant.get("tenant") != Some(&birth.tenant)
        || grant["revoked"] != false
        || grant["revision"].as_u64().is_none_or(|rev| rev == 0)
        || frozen["projectPath"] != birth.project
        || frozen["recipientId"] != request.conversation_id
        || coordinator == request.conversation_id
        || source["conversationId"] != coordinator
        || !source.as_object().is_some_and(|source| source.len() == 3)
        || (file_limits.is_none() && !tool_free_consultation_profile(&frozen["profile"]))
        || ["delegation", "coordinatorWake"]
            .iter()
            .any(|field| !frozen[*field].is_null())
        || ["attachments", "acceptance"].iter().any(|field| {
            frozen
                .get(*field)
                .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
        })
    {
        return Err(conflict("Project grant does not admit this native worker"));
    }
    let (binding, version) = record(database, transaction, BINDINGS, &project_key)?
        .ok_or_else(|| conflict("Project coordination binding disappeared"))?;
    if !tofu_contracts::project_dispatch::coordination_binding_matches(
        &binding,
        version,
        owner,
        &birth.project,
        coordinator,
        &grant["bindingRevision"],
    ) {
        return Err(conflict("Project coordination binding changed"));
    }
    require_responsibility(
        database,
        transaction,
        &project_key,
        row,
        request.committed_at_ms,
    )?;
    check_participants(
        database,
        transaction,
        [coordinator, &request.conversation_id],
        &birth.project,
        created,
    )?;
    check_dependencies(database, transaction, row, &project_key, false)?;
    let source_id = source["turnId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid_input("Missing project source Turn"))?;
    let actual = get_with_projection(database, transaction, coordinator, source_id, false, None)?
        .ok_or_else(|| conflict("Project source Turn disappeared"))?;
    let actual: Value = serde_json::from_slice(&actual)
        .map_err(|_| invalid_data("malformed project source Turn"))?;
    if actual["actor"] != "human"
        || actual["projectionRevision"] != source["projectionRevision"]
        || source["projectionRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
    {
        return Err(conflict("Project human source Turn changed"));
    }

    let mut pair = request.clone();
    pair.project_birth = None;
    pair.defaults.allow_create = false;
    pair.require_lane_idle = true;
    pair.reject_if_human_queued = true;
    pair.input_actor = "virtual_user".into();
    pair.input_attempt_id = Some(uuid::Uuid::new_v4().to_string());
    pair.input_projection = json!({
        "role":"user", "content":brief, "_initiator":"brain",
        "_projectAssignmentId":birth.assignment_id, "_projectAuthorizationSource":source,
    })
    .as_object()
    .cloned()
    .ok_or_else(|| invalid_data("project birth input projection must be a JSON object"))?;
    pair.config = json!({
        (ADMISSION): {
            "version":1,"owner":owner,"tenant":birth.tenant,"projectPath":birth.project,
            "assignmentId":birth.assignment_id,"revision":grant["revision"],"recipientId":request.conversation_id
        },
        (CONSULTATION): (requests == 1).then(|| request_fingerprint(frozen)),
        "model":model,"executionLimits":{
            "max_tokens":tokens, "max_model_requests":requests,"max_tool_calls":0,"deadline":deadline
        },
    })
    .as_object()
    .cloned()
    .ok_or_else(|| invalid_data("project birth config must be a JSON object"))?;
    if let Some(limits) = file_limits {
        pair.config.remove(CONSULTATION);
        pair.config
            .insert(FILE_GRANT.into(), json!(request_fingerprint(frozen)));
        pair.config.insert("executionLimits".into(), json!(limits));
    }
    if !frozen["reworkOf"].is_null() {
        pair.config
            .insert(LINKED_REWORK_CONFIG.into(), Value::Bool(true));
    }
    if document.is_segmented() {
        pair.config.insert(
            tofu_contracts::project_dispatch::SEGMENTED_GRANT_CONFIG.into(),
            Value::Bool(true),
        );
    }

    let response = super::create_pair(database, transaction, &pair)?;
    let mut response: Value = serde_json::from_slice(&response)
        .map_err(|_| invalid_data("malformed project Turn birth response"))?;
    if response["aborted"] == true {
        return encode_response(&response);
    }
    if response["idempotentReplay"] == true
        || response["turn"]["turnId"] != pair.output_turn_id
        || response["attempt"]["attemptId"] != pair.output_attempt_id
    {
        return Err(conflict(
            "Project Turn command has a different birth association",
        ));
    }
    let execution = json!({"turnId":pair.output_turn_id,"attemptId":pair.output_attempt_id});
    document.record_mut()["execution"] = execution.clone();
    put(
        database,
        transaction,
        format!("{project_key}:assignments:{}", document.storage_id),
        document.version,
        document.stored_value(),
        request.committed_at_ms,
    )?;
    put(
        database,
        transaction,
        receipt_key,
        0,
        &json!({
            "request":identity,"execution":execution
        }),
        request.committed_at_ms,
    )?;
    response["projectExecution"] = execution;
    response["_needsStart"] = json!(false);
    encode_response(&response)
}

fn request_fingerprint(request: &Value) -> String {
    format!("{:x}", Sha256::digest(request.to_string().as_bytes()))
}

/// Reserve the complete grant before the only admitted physical model request.
/// The Turn entry transaction shares the assignment write and all live witnesses.
pub(super) fn reserve_model(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
    conversation_id: &str,
    task_id: &str,
    now_ms: u64,
    project_segmented_grants: bool,
) -> io::Result<Value> {
    let config = attempt
        .get("_config")
        .ok_or_else(|| invalid_data("Missing project config"))?;
    let admission = &config[ADMISSION];
    let owner = transaction.owner_user_id();
    let id = admission["assignmentId"]
        .as_str()
        .ok_or_else(|| invalid_input("Missing assignment identity"))?;
    let project = admission["projectPath"]
        .as_str()
        .ok_or_else(|| invalid_input("Missing project identity"))?;
    let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let receipt_key = format!("{project_key}:birth_receipts:{id}");
    let (receipt, _) = record(database, transaction, contract::DOCUMENTS, &receipt_key)?
        .ok_or_else(|| conflict("Missing verified project birth receipt"))?;
    let execution = json!({"turnId":attempt["turnId"],"attemptId":attempt["attemptId"]});
    let mut document = assignment_document(database, transaction, &project_key, id)?
        .ok_or_else(|| conflict("Project grant disappeared"))?;
    if document.is_segmented() && !project_segmented_grants {
        return Err(conflict(
            "The worker cannot settle a segmented project grant",
        ));
    }
    let row = document.record();
    let grant = &row["grant"];
    let request = &row["request"];
    let budget = &request["budget"];
    let created = grant["createdAt"]
        .as_f64()
        .filter(|n| *n > 0.0)
        .ok_or_else(|| conflict("Project grant date changed"))?;
    let deadline = budget["deadline"]
        .as_f64()
        .filter(|n| *n > now_ms as f64 / 1000.0)
        .ok_or_else(|| conflict("Project grant expired"))?;
    let tokens = budget["maxTokens"]
        .as_u64()
        .filter(|n| (1..=i32::MAX as u64).contains(n))
        .ok_or_else(|| conflict("Project token allowance changed"))?;
    if receipt["execution"] != execution
        || row["execution"] != execution
        || row["id"] != id
        || admission["owner"] != owner
        || admission["recipientId"] != conversation_id
        || grant["owner"] != owner
        || grant["tenant"] != admission["tenant"]
        || grant["revision"] != admission["revision"]
        || grant["revoked"] != false
        || request["recipientId"] != conversation_id
        || request["projectPath"] != project
        || request["model"] != config["model"]
        || budget["maxModelRequests"] != 1
        || config[CONSULTATION] != request_fingerprint(request)
        || config["executionLimits"]
            != json!({
                "max_tokens":tokens,"max_model_requests":1,"max_tool_calls":0,"deadline":deadline
            })
        || row
            .get("modelAttempts")
            .is_some_and(|events| !events.as_array().is_some_and(Vec::is_empty))
    {
        return Err(conflict(
            "Project consultation dispatch authorization changed or was consumed",
        ));
    }
    let coordinator = request["coordinatorId"]
        .as_str()
        .ok_or_else(|| conflict("Missing project Coordinator identity"))?;
    let (binding, version) = record(database, transaction, BINDINGS, &project_key)?
        .ok_or_else(|| conflict("Project coordination binding disappeared"))?;
    if !tofu_contracts::project_dispatch::coordination_binding_matches(
        &binding,
        version,
        owner,
        project,
        coordinator,
        &grant["bindingRevision"],
    ) {
        return Err(conflict("Project coordination binding changed"));
    }
    require_responsibility(database, transaction, &project_key, row, now_ms)?;
    check_participants(
        database,
        transaction,
        [coordinator, conversation_id],
        project,
        created,
    )?;
    check_dependencies(
        database,
        transaction,
        row,
        &project_key,
        dependency_evidence_consumed(request, config),
    )?;
    let source = &request["authorizationSource"];
    let source_id = source["turnId"]
        .as_str()
        .ok_or_else(|| conflict("Missing project source Turn"))?;
    let source_turn =
        get_with_projection(database, transaction, coordinator, source_id, false, None)?
            .ok_or_else(|| conflict("Project source Turn disappeared"))?;
    let source_turn: Value = serde_json::from_slice(&source_turn)
        .map_err(|_| invalid_data("Malformed project source Turn"))?;
    if source_turn["actor"] != "human"
        || source_turn["projectionRevision"] != source["projectionRevision"]
    {
        return Err(conflict("Project human source Turn changed"));
    }

    let nonce = format!("{:x}", Sha256::digest(task_id.as_bytes()));
    let event = json!({
        "root_task_id":task_id,"attempt_task_id":task_id,"attempt_ordinal":1,
        "reserved_tokens":tokens,"phase":"dispatch_intent","reported_tokens":0,
        "usage_complete":false,"account_observed_tokens":0,"account_nonce":&nonce[..32],
    });
    document.record_mut()["modelAttempts"] = json!([event]);
    put(
        database,
        transaction,
        format!("{project_key}:assignments:{}", document.storage_id),
        document.version,
        document.stored_value(),
        now_ms,
    )?;
    Ok(
        json!({"event":event,"brief":request_brief(document.record())?,"deadline":deadline,"tokens":tokens,
        "transactionalSettlement":true}),
    )
}

fn request_brief(row: &Value) -> io::Result<&str> {
    row["request"]["brief"]
        .as_str()
        .filter(|brief| !brief.trim().is_empty())
        .ok_or_else(|| conflict("Missing project consultation brief"))
}

fn require_responsibility(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &str,
    assignment: &Value,
    now: u64,
) -> io::Result<()> {
    if assignment["grant"].get("responsibility").is_none() {
        return Ok(());
    }
    let namespace = tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE;
    let envelope = crate::automation_run::read(database, transaction, namespace, key)?
        .ok_or_else(|| conflict("Standing responsibility disappeared"))?;
    if !tofu_contracts::project_responsibility::child_admitted(
        &envelope["value"],
        assignment,
        now as f64 / 1000.0,
    ) {
        return Err(conflict(
            "Standing responsibility no longer admits this child",
        ));
    }
    Ok(())
}

/// Fence a public queue operation to the immutable owner-bound birth receipt.
pub(super) fn check_scope_cancellation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
    recipient: &str,
    tenant: &Value,
    change_id: &str,
) -> io::Result<()> {
    let refusal = || conflict("No exact withdrawn scope association for this Attempt");
    let config = attempt.get("_config").ok_or_else(refusal)?;
    let admission = &config[ADMISSION];
    let project = admission["projectPath"].as_str().ok_or_else(refusal)?;
    let assignment = admission["assignmentId"].as_str().ok_or_else(refusal)?;
    let owner = transaction.owner_user_id();
    if admission["owner"] != owner
        || admission["tenant"] != *tenant
        || admission["recipientId"] != recipient
    {
        return Err(refusal());
    }
    let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let key = format!(
        "{project_key}:scope_changes:{:x}",
        Sha256::digest(change_id.as_bytes())
    );
    let (scope, _) =
        record(database, transaction, contract::DOCUMENTS, &key)?.ok_or_else(refusal)?;
    let row = assignment_document(database, transaction, &project_key, assignment)?
        .ok_or_else(refusal)?;
    let witness = tofu_contracts::project_dispatch::ScopeCancellation {
        owner,
        tenant,
        project,
        assignment,
        recipient,
        turn: attempt
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(refusal)?,
        attempt: attempt
            .get("attemptId")
            .and_then(Value::as_str)
            .ok_or_else(refusal)?,
    };
    if !witness.authorizes(&scope["record"], change_id, row.record()) {
        return Err(refusal());
    }
    Ok(())
}

pub(super) fn check_queue_association(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
    conversation_id: &str,
    expected_assignment: &str,
    tenant: &Value,
    cancel_only: bool,
) -> io::Result<()> {
    let refusal = || conflict("Project consultation is no longer the staged association");
    let config = attempt.get("_config").ok_or_else(refusal)?;
    let admission = &config[ADMISSION];
    let owner = transaction.owner_user_id();
    let project = admission["projectPath"].as_str().ok_or_else(refusal)?;
    if admission["assignmentId"] != expected_assignment
        || admission["owner"] != owner
        || admission["tenant"] != *tenant
        || admission["recipientId"] != conversation_id
        || (!config[CONSULTATION].is_string() && !config[FILE_GRANT].is_string())
    {
        return Err(refusal());
    }
    let key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let receipt_key = format!("{key}:birth_receipts:{expected_assignment}");
    let document = assignment_document(database, transaction, &key, expected_assignment)?
        .ok_or_else(refusal)?;
    let row = document.record();
    let (receipt, _) =
        record(database, transaction, contract::DOCUMENTS, &receipt_key)?.ok_or_else(refusal)?;
    let execution = json!({"turnId":attempt["turnId"],"attemptId":attempt["attemptId"]});
    if receipt["execution"] != execution
        || row["execution"] != execution
        || row["id"] != expected_assignment
        || row["grant"]["owner"] != owner
        || row["grant"]["tenant"] != *tenant
        || !tofu_contracts::project_dispatch::queue_grant_matches(
            &row["grant"],
            admission,
            cancel_only,
        )
        || row["request"]["projectPath"] != project
        || row["request"]["recipientId"] != conversation_id
        || {
            let marker = if row["request"]["profile"]["mode"] == "files" {
                FILE_GRANT
            } else {
                CONSULTATION
            };
            config[marker] != request_fingerprint(&row["request"])
        }
    {
        return Err(refusal());
    }
    if !cancel_only {
        check_dependencies(
            database,
            transaction,
            row,
            &key,
            dependency_evidence_consumed(&row["request"], config),
        )?;
    }
    Ok(())
}
