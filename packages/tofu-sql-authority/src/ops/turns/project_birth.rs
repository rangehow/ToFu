//! Atomic draft birth for an existing finite, tool-free project consultation.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::project_dispatch::{
    dependency_evidence_consumed, dependency_states_permit, segmented_ready, tool_free_consultation_profile,
    DependencyScope, DispatchDocument, ProjectDependency, ProjectDependencyGraph, LINKED_REWORK_CONFIG,
};
use tofu_contracts::project_file_grant::{FileGrantEffect, FileGrantLimits, MARKER as FILE_GRANT};
use tofu_contracts::project_model_settlement::ModelSettlement;

use super::core::{now_ms, turn_identity};
use crate::codec::load;
use crate::error::{fail, OpResult};
use crate::ops::project_dispatch::{record_get, record_put};
use crate::params;
use crate::payload::Payload;
use crate::session::Session;

pub(super) const MODE: &str = "project_dispatch_birth_v1";
pub(super) const CONSULTATION: &str = "_projectConsultationV1";
const ADMISSION: &str = "_projectDispatchAdmission";
const DOCUMENTS: &str = "project.dispatch.documents.v2";
const HEADS: &str = "project.dispatch.heads.v2";
const BINDINGS: &str = "project.coordination.binding.v1";
const STOP_RECORDS: [&str; 2] = ["project.dispatch.stop.v1", "conversation.pending_abort.v1"];

fn record(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    session.lock_key("record", &format!("{namespace}:{key}"))?;
    record_get(session, namespace, key)
}

pub(in crate::ops) fn assignment_document(
    session: &Session<'_>,
    project_key: &str,
    id: &str,
) -> OpResult<Option<DispatchDocument>> {
    let hashed = format!("{:x}", Sha256::digest(id.as_bytes()));
    let direct = record(session, DOCUMENTS, &format!("{project_key}:assignments:{id}"))?;
    let segmented = record(session, DOCUMENTS, &format!("{project_key}:assignments:{hashed}"))?;
    let Ok(document) = DispatchDocument::resolve_envelopes(id, &hashed, direct, segmented) else {
        return fail("database_conflict", "Project assignment identity has inconsistent storage evidence");
    };
    if document.as_ref().is_some_and(DispatchDocument::is_segmented)
        && !segmented_ready(&record_get(session, HEADS, project_key)?["value"])
    {
        return fail("database_conflict", "Project grant cutover has not finished");
    }
    Ok(document)
}

fn put_assignment(session: &Session<'_>, project_key: &str, document: &DispatchDocument) -> OpResult<()> {
    let Ok(version) = i64::try_from(document.version) else {
        return fail("database_integrity", "Project consultation version is unavailable");
    };
    record_put(
        session,
        DOCUMENTS,
        &format!("{project_key}:assignments:{}", document.storage_id),
        version,
        document.stored_value(),
    )?;
    Ok(())
}

pub(in crate::ops) fn settle_model_request(
    session: &Session<'_>,
    owner: i64,
    project: &str,
    key: &str,
    settlement: &ModelSettlement,
) -> OpResult<Value> {
    use super::read::{attempt_get, turn_get};
    session.lock_key("turn_conversation", &format!("{owner}:{}", settlement.conversation_id))?;
    let job =
        super::super::worker_jobs::claimed_job(session, &settlement.task_id, owner, &json!(settlement.worker_claim))?;
    if job["taskKind"] != "conversation-attempt" || job["payload"]["attemptId"] != settlement.attempt_id {
        return fail("database_conflict", "Project settlement escaped its worker job");
    }
    let turn = json!({"user_id":owner,"conversation_id":settlement.conversation_id,"turn_id":settlement.turn_id,"include_projection":false});
    let attempt = json!({"user_id":owner,"attempt_id":settlement.attempt_id,"include_execution_config":true});
    if !settlement.matches_attempt(
        &attempt_get(session, attempt.as_object().expect("attempt payload"))?,
        &turn_get(session, turn.as_object().expect("Turn payload"))?,
        owner as u64,
        project,
    ) {
        return fail("database_conflict", "Project settlement escaped its live Attempt");
    }
    let Some(mut document) = assignment_document(session, key, &settlement.assignment_id)? else {
        return fail("database_conflict", "Project settlement assignment disappeared");
    };
    match settlement.settle(document.record(), owner as u64, project) {
        Ok(Some(attempts)) => {
            document.record_mut()["modelAttempts"] = attempts;
            put_assignment(session, key, &document)?;
        }
        Ok(None) => {}
        Err(error) => return fail("database_conflict", error),
    }
    Ok(json!({"ok":true}))
}

pub(in crate::ops) fn apply_file_grant_effect(
    session: &Session<'_>,
    owner: i64,
    project: &str,
    key: &str,
    effect: &FileGrantEffect,
) -> OpResult<Value> {
    use super::read::{attempt_get, turn_get};
    session.lock_key("turn_conversation", &format!("{owner}:{}", effect.conversation_id))?;
    let job = super::super::worker_jobs::claimed_job(session, &effect.task_id, owner, &json!(effect.worker_claim))?;
    if job["taskKind"] != "conversation-attempt"
        || job["payload"]["attemptId"] != effect.attempt_id
        || (!effect.is_settlement() && job["cancelRequestedAtMs"].as_i64().is_some_and(|when| when > 0))
    {
        return fail("database_conflict", "Project file effect escaped its worker job");
    }
    let turn_args = json!({"user_id":owner,"conversation_id":effect.conversation_id,"turn_id":effect.turn_id,"include_projection":false});
    let attempt_args = json!({"user_id":owner,"attempt_id":effect.attempt_id,"include_execution_config":true});
    let turn = turn_get(session, turn_args.as_object().expect("Turn payload"))?;
    let attempt = attempt_get(session, attempt_args.as_object().expect("Attempt payload"))?;
    if !effect.matches_attempt(&attempt, &turn, owner as u64, project) {
        return fail("database_conflict", "Project file effect escaped its live Attempt");
    }
    let Some(mut document) = assignment_document(session, key, &effect.assignment_id)? else {
        return fail("database_conflict", "Project file effect assignment disappeared");
    };
    let row = document.record();
    if !effect.is_settlement() {
        let Some(coordinator) = row["request"]["coordinatorId"].as_str() else {
            return fail("database_conflict", "Project file Coordinator is missing");
        };
        let Some(created) = row["grant"]["createdAt"].as_f64() else {
            return fail("database_conflict", "Project file grant date is missing");
        };
        let binding = record(session, BINDINGS, key)?;
        if !tofu_contracts::project_dispatch::coordination_binding_matches(
            &binding["value"],
            binding["version"].as_u64().unwrap_or_default(),
            owner as u64,
            project,
            coordinator,
            &row["grant"]["bindingRevision"],
        ) {
            return fail("database_conflict", "Project file coordination binding changed");
        }
        validate_live(
            session,
            owner,
            &effect.conversation_id,
            project,
            coordinator,
            &row["grant"],
            &row["request"]["authorizationSource"],
            created,
            key,
        )?;
        check_dependencies(session, owner, row, key, true)?;
    }
    let update = match effect
        .apply(row, &attempt["config"], now_ms() as f64 / 1000.0, |bytes| format!("{:x}", Sha256::digest(bytes)))
    {
        Ok(update) => update,
        Err(reason) => return fail("database_conflict", reason),
    };
    if row[update.field] != update.entries {
        document.record_mut()[update.field] = update.entries;
        put_assignment(session, key, &document)?;
    }
    Ok(json!({"ok":true,"receipt":update.receipt}))
}

pub(in crate::ops) fn verify_linked_rework(
    session: &Session<'_>,
    owner: i64,
    project: &str,
    key: &str,
    assignment: &Value,
) -> OpResult<()> {
    if assignment["grant"]["owner"] != owner || assignment["request"]["projectPath"] != project {
        return fail("database_conflict", "Invalid linked project rework scope");
    }
    check_dependencies(session, owner, assignment, key, false)
}

fn check_dependencies(session: &Session<'_>, owner: i64, row: &Value, project_key: &str, born: bool) -> OpResult<()> {
    let request = &row["request"];
    let Some(project) = request["projectPath"].as_str() else {
        return fail("database_conflict", "Missing project consultation dependency identity");
    };
    let Some(mut graph) = ProjectDependencyGraph::new(row) else {
        return fail("database_conflict", "Invalid project consultation prerequisites");
    };
    if graph.is_empty() {
        return Ok(());
    }
    let binding = record(session, BINDINGS, project_key)?;
    let scope = DependencyScope { owner: owner as u64, tenant: &row["grant"]["tenant"], project };
    while let Some(id) = graph.next_assignment() {
        let Some(document) = assignment_document(session, project_key, &id)? else {
            continue;
        };
        let mut node = ProjectDependency { assignment: document.into_record(), ..Default::default() };
        let assignment = &node.assignment;
        if let (Some(recipient), Some(coordinator), Some(created)) = (
            assignment["request"]["recipientId"].as_str(),
            assignment["request"]["coordinatorId"].as_str(),
            assignment["grant"]["createdAt"].as_f64().filter(|date| *date >= 0.0),
        ) {
            (node.participants_valid, node.stopped) =
                participant_evidence(session, owner, project, [coordinator, recipient], created)?;
            if !born && node.participants_valid && !node.stopped {
                let receipt = record(session, DOCUMENTS, &format!("{project_key}:birth_receipts:{id}"))?;
                let execution = &receipt["value"]["execution"];
                if let (Some(attempt_id), Some(turn_id)) =
                    (execution["attemptId"].as_str(), execution["turnId"].as_str())
                {
                    if *execution != assignment["execution"] {
                        graph.add(id, node, &scope);
                        continue;
                    }
                    let attempt_req = Payload::from_iter([
                        ("user_id".into(), json!(owner)),
                        ("attempt_id".into(), json!(attempt_id)),
                        ("include_execution_config".into(), json!(true)),
                    ]);
                    let attempt = super::read::attempt_get(session, &attempt_req)?;
                    let files = assignment["request"]["profile"]["mode"] == "files";
                    let marker = if files { FILE_GRANT } else { CONSULTATION };
                    if attempt["config"][marker] == request_fingerprint(&assignment["request"]) {
                        if let Some(task) = attempt["taskId"].as_str().filter(|_| files) {
                            session.lock_key("integration.workspace", &format!("{owner}|{project}|{task}"))?;
                            node.workspace = crate::ops::integration::owned_workspace(session, owner, project, task)?;
                        }
                        node.attempt = attempt;
                    }
                    let turn_req = Payload::from_iter([
                        ("user_id".into(), json!(owner)),
                        ("conversation_id".into(), json!(recipient)),
                        ("turn_id".into(), json!(turn_id)),
                        ("include_projection".into(), json!(false)),
                    ]);
                    node.turn = super::read::turn_get(session, &turn_req)?;
                }
            }
        }
        graph.add(id, node, &scope);
    }
    if !dependency_states_permit(&graph.states(&scope, &binding["value"]), born) {
        return fail("database_conflict", "Project consultation prerequisite is no longer ready");
    }
    Ok(())
}

pub(super) fn create_pair(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (recipient, owner) = turn_identity(payload)?;
    let Some(conversation_revision) = payload.get("expected_conversation_revision").and_then(Value::as_u64) else {
        return fail("database_protocol_error", "Project birth requires the recipient conversation revision");
    };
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
    }) {
        return fail("database_protocol_error", "Invalid project birth fields");
    }
    let Some(body) = payload.get("project_birth").filter(|body| body.as_object().is_some_and(|body| body.len() == 4))
    else {
        return fail("database_protocol_error", "Invalid project birth");
    };
    let (Some(id), Some(project), Some(tenant), Some(version)) = (
        body["assignment_id"].as_str(),
        body["project_path"].as_str(),
        body.get("tenant"),
        body["assignment_version"].as_i64(),
    ) else {
        return fail("database_protocol_error", "Invalid project birth identity");
    };
    let command = format!("project-dispatch:{id}");
    if id.is_empty()
        || id.len() > 256 - "project-dispatch:".len()
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        || project.trim().is_empty()
        || project.chars().count() > 4096
        || project.contains('\0')
        || version <= 0
        || !tenant.is_null() && !tenant.as_str().is_some_and(|tenant| tenant.chars().count() <= 256)
        || payload.get("command_id").and_then(Value::as_str) != Some(command.as_str())
    {
        return fail("database_protocol_error", "Invalid project birth identity");
    }

    let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let receipt_key = format!("{project_key}:birth_receipts:{id}");
    let identity = json!({
        "assignment_version":version, "tenant":tenant, "conversation":recipient,
        "conversation_revision":conversation_revision,
    });
    let receipt = record(session, DOCUMENTS, &receipt_key)?;
    if !receipt.is_null() {
        if receipt["value"]["request"] != identity {
            return fail("database_conflict", "Project birth command differs from the original receipt");
        }
        return Ok(json!({
            "projectExecution":receipt["value"]["execution"], "_needsStart":false,"idempotentReplay":true
        }));
    }
    let Some(mut assignment) = assignment_document(session, &project_key, id)?
        .filter(|assignment| i64::try_from(assignment.version).ok() == Some(version))
    else {
        return fail("database_conflict", "Project assignment version changed");
    };
    let row = assignment.record();
    let grant = &row["grant"];
    let frozen = &row["request"];
    let source = &frozen["authorizationSource"];
    let file_limits = FileGrantLimits::from_request(frozen).filter(|_| tenant.is_null());
    let budget = &frozen["budget"];
    let Some(coordinator) = frozen["coordinatorId"].as_str().filter(|id| !id.is_empty()) else {
        return fail("database_protocol_error", "Missing Coordinator conversation");
    };
    let Some(created) = grant["createdAt"].as_f64().filter(|time| *time > 0.0) else {
        return fail("database_protocol_error", "Invalid project grant date");
    };
    let Some(deadline) =
        budget["deadline"].as_f64().filter(|deadline| *deadline > created && *deadline > now_ms() as f64 / 1000.0)
    else {
        return fail("database_conflict", "Project grant expired");
    };
    let caps = ["maxTokens", "maxModelRequests"]
        .map(|field| budget[field].as_u64().filter(|cap| (1..=i32::MAX as u64).contains(cap)));
    let [Some(tokens), Some(requests)] = caps else {
        return fail("database_protocol_error", "Project birth requires finite positive budget caps");
    };
    let (Some(model), Some(brief)) = (
        frozen["model"].as_str().filter(|value| !value.is_empty()),
        frozen["brief"].as_str().filter(|value| !value.trim().is_empty()),
    ) else {
        return fail("database_protocol_error", "Missing project grant model or brief");
    };
    if row["id"] != id
        || row.get("execution") != Some(&Value::Null)
        || grant["owner"] != owner
        || grant.get("tenant") != Some(tenant)
        || grant["revoked"] != false
        || grant["revision"].as_u64().is_none_or(|rev| rev == 0)
        || frozen["projectPath"] != project
        || frozen["recipientId"] != recipient
        || coordinator == recipient
        || source["conversationId"] != coordinator
        || !source.as_object().is_some_and(|source| source.len() == 3)
        || (file_limits.is_none() && !tool_free_consultation_profile(&frozen["profile"]))
        || ["delegation", "coordinatorWake"].iter().any(|field| !frozen[*field].is_null())
        || ["attachments", "acceptance"]
            .iter()
            .any(|field| frozen.get(*field).is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty)))
    {
        return fail("database_conflict", "Project grant does not admit this native worker");
    }
    validate_live(session, owner, recipient.as_str(), project, coordinator, grant, source, created, &project_key)?;
    require_responsibility(session, &project_key, row, now_ms())?;
    check_dependencies(session, owner, row, &project_key, false)?;
    let mut pair = json!({
        "user_id":owner,"conversation_id":recipient,"command_id":command,
        "expected_conversation_revision":conversation_revision,"input_actor":"virtual_user",
        "require_lane_idle":true,"reject_if_human_queued":true,
        "input_projection":{
            "role":"user","content":brief,"_initiator":"brain",
            "_projectAssignmentId":id,"_projectAuthorizationSource":source,
        },
        "config":{
            (ADMISSION):{
                "version":1,"owner":owner,"tenant":tenant,"projectPath":project,
                "assignmentId":id,"revision":grant["revision"],"recipientId":recipient,
            },
            (CONSULTATION): (requests == 1).then(|| request_fingerprint(frozen)),
            "model":model,"executionLimits":{
                "max_tokens":tokens,"max_model_requests":requests,"max_tool_calls":0,"deadline":deadline
            }
        },
    });
    if let Some(limits) = file_limits {
        let config = pair["config"].as_object_mut().expect("project Attempt config");
        config.remove(CONSULTATION);
        config.insert(FILE_GRANT.into(), json!(request_fingerprint(frozen)));
        config.insert("executionLimits".into(), json!(limits));
    }
    if !frozen["reworkOf"].is_null() {
        pair["config"][LINKED_REWORK_CONFIG] = Value::Bool(true);
    }
    if assignment.is_segmented() {
        pair["config"][tofu_contracts::project_dispatch::SEGMENTED_GRANT_CONFIG] = Value::Bool(true);
    }
    let Some(pair_obj) = pair.as_object() else {
        return fail("database_internal", "Project Turn birth request must be an object");
    };
    let mut response = super::write::create_pair(session, pair_obj)?;
    if response["aborted"] == true {
        return fail("database_conflict", "Project participant stopped after grant");
    }
    let (Some(turn_id), Some(attempt_id)) =
        (response["turn"]["turnId"].as_str(), response["attempt"]["attemptId"].as_str())
    else {
        return fail("database_protocol_error", "Missing project Turn birth association");
    };
    if response["idempotentReplay"] == true {
        return fail("database_conflict", "Project Turn command has a different birth association");
    }
    let execution = json!({"turnId":turn_id,"attemptId":attempt_id});
    assignment.record_mut()["execution"] = execution.clone();
    put_assignment(session, &project_key, &assignment)?;
    record_put(session, DOCUMENTS, &receipt_key, 0, &json!({"request":identity,"execution":execution}))?;
    response["projectExecution"] = execution;
    response["_needsStart"] = json!(false);
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
fn validate_live(
    session: &Session<'_>,
    owner: i64,
    recipient: &str,
    project: &str,
    coordinator: &str,
    grant: &Value,
    source: &Value,
    created: f64,
    project_key: &str,
) -> OpResult<()> {
    let binding = record(session, BINDINGS, project_key)?;
    if !tofu_contracts::project_dispatch::coordination_binding_matches(
        &binding["value"],
        binding["version"].as_u64().unwrap_or(0),
        owner as u64,
        project,
        coordinator,
        &grant["bindingRevision"],
    ) {
        return fail("database_conflict", "Project coordination binding changed");
    }
    validate_participants(session, owner, project, [coordinator, recipient], created)?;
    let (Some(source_id), Some(source_rev)) = (
        source["turnId"].as_str().filter(|id| !id.is_empty()),
        source["projectionRevision"].as_i64().filter(|rev| *rev > 0),
    ) else {
        return fail("database_protocol_error", "Missing project source Turn");
    };
    let actual = session.fetch_one_for_update(
        "SELECT actor, projection_revision FROM storage_conversation_turns WHERE conversation_id=? AND user_id=? AND turn_id=?",
        &params![coordinator, owner, source_id],
    )?;
    if !actual
        .is_some_and(|row| row.text("actor") == "human" && row.int("projection_revision").ok() == Some(source_rev))
    {
        return fail("database_conflict", "Project human source Turn changed");
    }
    Ok(())
}

fn require_responsibility(session: &Session<'_>, project_key: &str, assignment: &Value, now: i64) -> OpResult<()> {
    if assignment["grant"].get("responsibility").is_none() {
        return Ok(());
    }
    let namespace = tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE;
    let current = record(session, namespace, project_key)?;
    if !tofu_contracts::project_responsibility::child_admitted(&current["value"], assignment, now as f64 / 1000.0) {
        return fail("database_conflict", "Standing responsibility no longer admits this child");
    }
    Ok(())
}

pub(in crate::ops) fn validate_participants(
    session: &Session<'_>,
    owner: i64,
    project: &str,
    participants: [&str; 2],
    created: f64,
) -> OpResult<()> {
    match participant_evidence(session, owner, project, participants, created)? {
        (_, true) => fail("database_conflict", "Project participant stopped after grant"),
        (false, false) => fail("database_conflict", "Project participant conversation changed"),
        (true, false) => Ok(()),
    }
}

pub(in crate::ops) fn participant_evidence(
    session: &Session<'_>,
    owner: i64,
    project: &str,
    mut participants: [&str; 2],
    created: f64,
) -> OpResult<(bool, bool)> {
    participants.sort_unstable();
    let mut valid = true;
    let mut stopped = false;
    for participant in participants {
        let conversation = session.fetch_one_for_update(
            "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?",
            &params![participant, owner],
        )?;
        if let Some(conversation) = conversation {
            let settings = load(conversation.get("settings_json"))?;
            valid &= settings["projectPath"] == project && settings["archived"] != true && settings["readOnly"] != true;
        } else {
            valid = false;
        }
        let key = format!("{owner}:{:x}", Sha256::digest(participant.as_bytes()));
        for namespace in STOP_RECORDS {
            let stop = record(session, namespace, &key)?;
            let stop = &stop["value"];
            if !stop.is_null()
                && (stop["owner"] != owner
                    || stop["conversationId"] != participant
                    || stop["occurredAt"].as_f64().is_none_or(|time| time >= created || time < 0.0))
            {
                stopped = true;
            }
        }
    }
    Ok((valid, stopped))
}

fn request_fingerprint(request: &Value) -> String {
    format!("{:x}", Sha256::digest(crate::json::dumps_sorted(request)))
}

struct AssociatedGrant {
    project_key: String,
    document: DispatchDocument,
}

/// Read the current segmented grant and its immutable attempt birth receipt
/// under the same writer transaction as queue admission or model entry.
fn associated_grant(
    session: &Session<'_>,
    owner: i64,
    attempt: &crate::session::Row,
    config: &Value,
    expected_assignment: &str,
    tenant: &Value,
    cancel_only: bool,
) -> OpResult<AssociatedGrant> {
    let admission = &config[ADMISSION];
    let Some(project) = admission["projectPath"].as_str() else {
        return fail("database_conflict", "Missing project consultation identity");
    };
    let conversation = attempt.text("conversation_id");
    if admission["assignmentId"] != expected_assignment
        || admission["owner"] != owner
        || admission["tenant"] != *tenant
        || admission["recipientId"] != conversation
        || (!config[CONSULTATION].is_string() && !config[FILE_GRANT].is_string())
    {
        return fail("database_conflict", "Project consultation is no longer the staged association");
    }
    let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let receipt_key = format!("{project_key}:birth_receipts:{expected_assignment}");
    // Keep record order aligned with birth.
    let receipt = record(session, DOCUMENTS, &receipt_key)?;
    let Some(document) = assignment_document(session, &project_key, expected_assignment)? else {
        return fail("database_conflict", "Project consultation is no longer the staged association");
    };
    let row = document.record();
    let execution = json!({"turnId":attempt.text("turn_id"),"attemptId":attempt.text("attempt_id")});
    if receipt["value"]["execution"] != execution
        || row["execution"] != execution
        || row["id"] != expected_assignment
        || row["grant"]["owner"] != owner
        || row["grant"]["tenant"] != *tenant
        || !tofu_contracts::project_dispatch::queue_grant_matches(&row["grant"], admission, cancel_only)
        || row["request"]["projectPath"] != project
        || row["request"]["recipientId"] != conversation
        || {
            let marker = if row["request"]["profile"]["mode"] == "files" { FILE_GRANT } else { CONSULTATION };
            config[marker] != request_fingerprint(&row["request"])
        }
    {
        return fail("database_conflict", "Project consultation is no longer the staged association");
    }
    if !cancel_only {
        check_dependencies(session, owner, row, &project_key, dependency_evidence_consumed(&row["request"], config))?;
    }
    Ok(AssociatedGrant { project_key, document })
}

pub(super) fn check_scope_cancellation(
    session: &Session<'_>,
    owner: i64,
    attempt: &crate::session::Row,
    tenant: Option<&str>,
    change_id: &str,
) -> OpResult<()> {
    let config = load(attempt.get("config_json"))?;
    let admission = &config[ADMISSION];
    let (Some(project), Some(assignment)) = (admission["projectPath"].as_str(), admission["assignmentId"].as_str())
    else {
        return fail("database_conflict", "Missing retired project identity");
    };
    let recipient = attempt.text("conversation_id");
    let tenant = json!(tenant);
    if admission["owner"] != owner || admission["tenant"] != tenant || admission["recipientId"] != recipient {
        return fail("database_conflict", "Scope cancellation escaped the project Attempt");
    }
    let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
    let key = format!("{project_key}:scope_changes:{:x}", Sha256::digest(change_id.as_bytes()));
    let scope = record(session, DOCUMENTS, &key)?;
    let Some(row) = assignment_document(session, &project_key, assignment)? else {
        return fail("database_conflict", "Missing retired project grant");
    };
    let witness = tofu_contracts::project_dispatch::ScopeCancellation {
        owner: owner as u64,
        tenant: &tenant,
        project,
        assignment,
        recipient: &recipient,
        turn: &attempt.text("turn_id"),
        attempt: &attempt.text("attempt_id"),
    };
    if !witness.authorizes(&scope["value"]["record"], change_id, row.record()) {
        return fail("database_conflict", "No exact withdrawn scope association for this Attempt");
    }
    Ok(())
}

pub(super) fn check_queue_association(
    session: &Session<'_>,
    owner: i64,
    attempt: &crate::session::Row,
    assignment: &str,
    tenant: Option<&str>,
    cancel_only: bool,
) -> OpResult<()> {
    let config = load(attempt.get("config_json"))?;
    associated_grant(session, owner, attempt, &config, assignment, &json!(tenant), cancel_only)?;
    Ok(())
}

/// Reserve the single paid occurrence in the same transaction as worker entry.
pub(super) fn reserve_model(
    session: &Session<'_>,
    owner: i64,
    attempt: &crate::session::Row,
    config: &Value,
    task_id: &str,
    now: i64,
    project_segmented_grants: bool,
) -> OpResult<Value> {
    let admission = &config[ADMISSION];
    let Some(id) = admission["assignmentId"].as_str() else {
        return fail("database_conflict", "Missing project consultation identity");
    };
    let AssociatedGrant { project_key, mut document } =
        associated_grant(session, owner, attempt, config, id, &admission["tenant"], false)?;
    if document.is_segmented() && !project_segmented_grants {
        return fail("database_conflict", "The worker cannot settle a segmented project grant");
    }
    let row = document.record();
    let grant = &row["grant"];
    let request = &row["request"];
    let budget = &request["budget"];
    let Some(created) = grant["createdAt"].as_f64().filter(|n| *n > 0.0) else {
        return fail("database_conflict", "Project consultation grant date changed");
    };
    let Some(deadline) = budget["deadline"].as_f64().filter(|n| *n > now as f64 / 1000.0) else {
        return fail("database_conflict", "Project consultation grant expired");
    };
    let Some(tokens) = budget["maxTokens"].as_u64().filter(|n| (1..=i32::MAX as u64).contains(n)) else {
        return fail("database_conflict", "Project consultation token allowance changed");
    };
    let (Some(project), Some(coordinator), Some(brief)) = (
        request["projectPath"].as_str(),
        request["coordinatorId"].as_str(),
        request["brief"].as_str().filter(|text| !text.trim().is_empty()),
    ) else {
        return fail("database_conflict", "Missing project consultation evidence");
    };
    if budget["maxModelRequests"] != 1
        || request["model"] != config["model"]
        || config["executionLimits"]
            != json!({
                "max_tokens":tokens, "max_model_requests":1, "max_tool_calls":0, "deadline":deadline,
            })
        || row.get("modelAttempts").is_some_and(|events| !events.as_array().is_some_and(Vec::is_empty))
    {
        return fail("database_conflict", "Project consultation authorization changed or was consumed");
    }
    require_responsibility(session, &project_key, row, now)?;
    validate_live(
        session,
        owner,
        &attempt.text("conversation_id"),
        project,
        coordinator,
        grant,
        &request["authorizationSource"],
        created,
        &project_key,
    )?;
    let nonce = format!("{:x}", Sha256::digest(task_id.as_bytes()));
    let event = json!({
        "root_task_id":task_id,"attempt_task_id":task_id,"attempt_ordinal":1,
        "reserved_tokens":tokens,"phase":"dispatch_intent","reported_tokens":0,
        "usage_complete":false,"account_observed_tokens":0,"account_nonce":&nonce[..32],
    });
    let result =
        json!({"event":event,"brief":brief,"deadline":deadline,"tokens":tokens,"transactionalSettlement":true});
    document.record_mut()["modelAttempts"] = json!([event]);
    put_assignment(session, &project_key, &document)?;
    Ok(result)
}
