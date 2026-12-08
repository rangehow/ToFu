//! Admission planning for retrying existing project-dispatch grants. The
//! persistence owner supplies fresh scoped evidence and commits the fenced
//! draft. This module authorizes no new grant and does not launch a worker.

use std::collections::HashSet;

// batch.assignmentIds.maxItems in contracts/project_dispatch_v1.schema.json.
pub const MAX_BATCH_ASSIGNMENTS: usize = 8;

use serde_json::{json, Value};
use tofu_contracts::project_dispatch::tool_free_consultation_profile;

use crate::{
    deep_retire_part4::{
        pd_repo_check_binding, pd_repo_check_conversation, pd_repo_check_live_request,
        pd_repo_check_source_turn,
    },
    dispatch_core::scope_validate_profile_rules,
    dispatch_repo_core::{repo_admission_dict, repo_check_batches, repo_evidence_owner_matches},
};

/// An authenticated chat principal. The caller classifies the principal at
/// its authentication boundary, without accepting these values from the body.
#[derive(Clone, Copy)]
pub struct RetryPrincipal<'a> {
    pub owner: i64,
    pub tenant: Option<&'a str>,
    pub human: bool,
    pub chat_scope: bool,
}

pub struct OwnedConversation<'a> {
    pub id: &'a str,
    pub owner: i64,
    pub canonical_project: &'a str,
    pub metadata: &'a Value,
    /// `None` requires a successful authoritative lookup with no Stop record.
    pub last_stop_seconds: Option<f64>,
}

/// Evidence supplied by the owner-scoped repository, not by the retry caller.
/// A missing or unsuccessful prerequisite lookup is represented as unready.
pub struct RetryEvidence<'a> {
    pub binding: &'a Value,
    pub coordinator: OwnedConversation<'a>,
    pub recipient: OwnedConversation<'a>,
    pub source_turn: &'a Value,
    pub source_owner: i64,
    /// Rows projected by the dependency evaluator. Each carries the exact
    /// immutable reference and its current status.
    pub dependencies: &'a [Value],
    pub now_seconds: f64,
}

pub struct AssignmentRetry<'a> {
    pub id: &'a str,
    pub record_version: u64,
    pub assignment: &'a Value,
    pub evidence: RetryEvidence<'a>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum RetryRefusal {
    Forbidden,
    InvalidRecord,
    BindingChanged,
    ConversationUnavailable,
    Revoked,
    Stopped,
    Expired,
    SourceChanged,
    RequiresSpecializedAdmission,
    ManifestChanged,
}

#[derive(Debug, PartialEq)]
pub enum RetryPlan {
    /// Request a new Turn only via the fenced admission and execution owner.
    Admit(AdmissionDraft),
    /// A recorded association is evidence. It never authorizes a second Turn.
    Existing(Value),
    Deferred,
}

/// Immutable dispatch identity and optimistic witnesses. The execution owner
/// must enforce the stored model, budget and profile and recheck live fences.
#[derive(Debug, PartialEq)]
pub struct AdmissionDraft {
    assignment: Value,
    record_version: u64,
    admission: Value,
    source_witness: Value,
    recipient_revision: u64,
}

impl AdmissionDraft {
    pub fn assignment(&self) -> &Value {
        &self.assignment
    }

    pub fn assignment_record_version(&self) -> u64 {
        self.record_version
    }

    pub fn admission(&self) -> &Value {
        &self.admission
    }

    pub fn source_turn_witness(&self) -> &Value {
        &self.source_witness
    }

    pub fn recipient_revision(&self) -> u64 {
        self.recipient_revision
    }

    pub fn command_id(&self) -> String {
        format!(
            "project-dispatch:{}",
            self.assignment["id"]
                .as_str()
                .expect("validated assignment ID")
        )
    }

    /// Request an atomic, non-dispatched Attempt for a native project grant.
    /// The selected storage authority rechecks the live evidence before birth.
    pub fn native_birth_payload(&self) -> Option<Value> {
        let request = &self.assignment["request"];
        if (!tool_free_consultation_profile(&request["profile"])
            && tofu_contracts::project_file_grant::FileGrantLimits::from_request(request).is_none())
            || ["delegation", "coordinatorWake"]
                .iter()
                .any(|field| !request[*field].is_null())
            || ["attachments", "acceptance"].iter().any(|field| {
                request
                    .get(*field)
                    .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            })
            || tofu_contracts::project_dispatch::dependency_references(
                request,
                self.assignment["id"].as_str()?,
            )
            .is_none()
        {
            return None;
        }
        Some(json!({
            "user_id":self.admission["owner"],
            "conversation_id":self.admission["recipientId"],
            "command_id":self.command_id(),
            "dispatch_mode":"project_dispatch_birth_v1",
            "expected_conversation_revision":self.recipient_revision,
            "project_birth":{
                "project_path":self.admission["projectPath"],
                "tenant":self.admission["tenant"],
                "assignment_id":self.admission["assignmentId"],
                "assignment_version":self.record_version,
            }
        }))
    }
}

fn require_owner(principal: RetryPrincipal<'_>, grant: &Value) -> Result<(), RetryRefusal> {
    let tenant = principal.tenant.map_or(Value::Null, |tenant| json!(tenant));
    if !principal.human
        || !principal.chat_scope
        || principal.owner <= 0
        || grant["owner"].as_i64() != Some(principal.owner)
        || grant.get("tenant") != Some(&tenant)
    {
        return Err(RetryRefusal::Forbidden);
    }
    Ok(())
}

fn conversation_revision(
    evidence: &OwnedConversation<'_>,
    owner: i64,
    expected_id: &Value,
    project: &str,
) -> Result<u64, RetryRefusal> {
    if evidence.owner != owner
        || expected_id.as_str() != Some(evidence.id)
        || expected_id.as_str() == Some("")
    {
        return Err(RetryRefusal::ConversationUnavailable);
    }
    pd_repo_check_conversation(
        evidence.metadata,
        evidence.canonical_project,
        project,
        repo_evidence_owner_matches(evidence.metadata, owner),
    )
    .map_err(|_| RetryRefusal::ConversationUnavailable)?;
    evidence.metadata["rev"]
        .as_u64()
        .ok_or(RetryRefusal::ConversationUnavailable)
}

pub fn plan_assignment_retry(
    principal: RetryPrincipal<'_>,
    project: &str,
    target: &AssignmentRetry<'_>,
) -> Result<RetryPlan, RetryRefusal> {
    let row = target.assignment;
    let request = &row["request"];
    let grant = &row["grant"];
    let evidence = &target.evidence;
    require_owner(principal, grant)?;

    if target.id.is_empty()
        || row["id"].as_str() != Some(target.id)
        || target.record_version == 0
        || grant["revision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
        || request["projectPath"].as_str() != Some(project)
        || project.is_empty()
        || grant["subject"].as_str().is_none_or(str::is_empty)
    {
        return Err(RetryRefusal::InvalidRecord);
    }
    match grant["revoked"].as_bool() {
        Some(true) => return Err(RetryRefusal::Revoked),
        None => return Err(RetryRefusal::InvalidRecord),
        Some(false) => {}
    }

    let binding_revision = grant
        .get("bindingRevision")
        .filter(|revision| revision.as_u64().is_some_and(|value| value > 0))
        .ok_or(RetryRefusal::BindingChanged)?;
    if !repo_evidence_owner_matches(evidence.binding, principal.owner) {
        return Err(RetryRefusal::BindingChanged);
    }
    pd_repo_check_binding(
        evidence.binding,
        project,
        evidence.coordinator.id,
        Some(binding_revision),
    )
    .map_err(|_| RetryRefusal::BindingChanged)?;
    conversation_revision(
        &evidence.coordinator,
        principal.owner,
        &request["coordinatorId"],
        project,
    )?;
    let recipient_revision = conversation_revision(
        &evidence.recipient,
        principal.owner,
        &request["recipientId"],
        project,
    )?;

    let created = grant["createdAt"]
        .as_f64()
        .filter(|time| *time >= 0.0 && time.is_finite())
        .ok_or(RetryRefusal::InvalidRecord)?;
    for stopped in [
        evidence.coordinator.last_stop_seconds,
        evidence.recipient.last_stop_seconds,
    ]
    .into_iter()
    .flatten()
    {
        if !stopped.is_finite() || stopped < 0.0 {
            return Err(RetryRefusal::InvalidRecord);
        }
        if stopped >= created {
            return Err(RetryRefusal::Stopped);
        }
    }

    let deadline = request["budget"]["deadline"]
        .as_f64()
        .ok_or(RetryRefusal::InvalidRecord)?;
    if !evidence.now_seconds.is_finite()
        || evidence.now_seconds < 0.0
        || !deadline.is_finite()
        || deadline <= created
        || ["maxTokens", "maxModelRequests"].iter().any(|field| {
            request["budget"][field]
                .as_u64()
                .is_none_or(|cap| cap == 0 || cap > i32::MAX as u64)
        })
    {
        return Err(RetryRefusal::InvalidRecord);
    }
    if deadline <= evidence.now_seconds {
        return Err(RetryRefusal::Expired);
    }
    pd_repo_check_live_request(request, project, true, evidence.now_seconds)
        .map_err(|_| RetryRefusal::InvalidRecord)?;

    let source = &request["authorizationSource"];
    if source["conversationId"] != request["coordinatorId"]
        || source["turnId"].as_str().is_none_or(str::is_empty)
        || source["projectionRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
    {
        return Err(RetryRefusal::SourceChanged);
    }
    if ["steerId", "ownerDelegation", "guidanceId"]
        .iter()
        .any(|kind| source.get(kind).is_some())
        || !request["delegation"].is_null()
        || !request["coordinatorWake"].is_null()
        || matches!(
            request["profile"]["mode"].as_str(),
            Some("project" | "coordinator")
        )
    {
        return Err(RetryRefusal::RequiresSpecializedAdmission);
    }
    if pd_repo_check_source_turn(
        source,
        evidence.source_turn,
        evidence.source_owner == principal.owner
            && repo_evidence_owner_matches(evidence.source_turn, principal.owner),
        "human",
    )["ok"]
        != true
    {
        return Err(RetryRefusal::SourceChanged);
    }

    let current_attempt = evidence
        .source_turn
        .get("currentAttemptId")
        .filter(|value| value.as_str().is_some() || value.is_null())
        .ok_or(RetryRefusal::SourceChanged)?;
    let source_status = evidence.source_turn["status"]
        .as_str()
        .filter(|status| !status.is_empty())
        .ok_or(RetryRefusal::SourceChanged)?;
    if !request["profile"].is_null() {
        scope_validate_profile_rules(&request["profile"])
            .map_err(|_| RetryRefusal::InvalidRecord)?;
    }
    if request["model"].as_str().is_none_or(str::is_empty)
        || request["brief"]
            .as_str()
            .is_none_or(|text| text.trim().is_empty())
    {
        return Err(RetryRefusal::InvalidRecord);
    }

    let dependencies = match request.get("dependencies") {
        None => &[][..],
        Some(value) => value
            .as_array()
            .ok_or(RetryRefusal::InvalidRecord)?
            .as_slice(),
    };
    let born = row
        .get("execution")
        .is_some_and(|execution| !execution.is_null());
    let mut prerequisites = HashSet::new();
    let mut ready = true;
    for reference in dependencies {
        let id = reference["assignmentId"]
            .as_str()
            .filter(|id| !id.is_empty() && *id != target.id)
            .ok_or(RetryRefusal::InvalidRecord)?;
        if !prerequisites.insert(id)
            || reference["grantRevision"]
                .as_u64()
                .is_none_or(|revision| revision == 0)
            || reference["resultRevision"]
                .as_u64()
                .is_none_or(|revision| revision == 0)
        {
            return Err(RetryRefusal::InvalidRecord);
        }
        let mut states = evidence
            .dependencies
            .iter()
            .filter(|state| state.get("reference") == Some(reference));
        if born {
            for state in states {
                match state["reason"].as_str() {
                    Some("revoked") => return Err(RetryRefusal::Revoked),
                    Some("stopped") => return Err(RetryRefusal::Stopped),
                    _ => {}
                }
            }
            continue;
        }
        let matching = states.next().filter(|state| state["status"] == "ready");
        ready &= matching.is_some() && states.next().is_none();
    }
    if !ready {
        return Ok(RetryPlan::Deferred);
    }
    match row.get("execution") {
        Some(Value::Null) => {}
        Some(association)
            if ["turnId", "attemptId"]
                .iter()
                .all(|field| association[field].as_str().is_some_and(|id| !id.is_empty())) =>
        {
            return Ok(RetryPlan::Existing(association.clone()))
        }
        _ => return Err(RetryRefusal::InvalidRecord),
    }

    Ok(RetryPlan::Admit(AdmissionDraft {
        assignment: row.clone(),
        record_version: target.record_version,
        admission: repo_admission_dict(principal.owner, project, row),
        source_witness: json!({
            "conversation_id":source["conversationId"],
            "turn_id":source["turnId"],
            "attempt_id":current_attempt.as_str().unwrap_or(""),
            "projection_revision":source["projectionRevision"],
            "status":source_status,
        }),
        recipient_revision,
    }))
}

/// Validate every immutable member before projecting independent child plans.
/// A bad manifest or foreign member refuses the entire batch before planning.
pub fn plan_batch_retry(
    principal: RetryPrincipal<'_>,
    project: &str,
    batch_id: &str,
    batch: &Value,
    children: &[AssignmentRetry<'_>],
) -> Result<Vec<Result<RetryPlan, RetryRefusal>>, RetryRefusal> {
    if children.is_empty()
        || children.len() > MAX_BATCH_ASSIGNMENTS
        || batch_id.is_empty()
        || batch["id"].as_str() != Some(batch_id)
        || batch["assignmentIds"]
            != json!(children.iter().map(|child| child.id).collect::<Vec<_>>())
    {
        return Err(RetryRefusal::ManifestChanged);
    }
    for child in children {
        require_owner(principal, &child.assignment["grant"])?;
        if child.assignment["id"].as_str() != Some(child.id) {
            return Err(RetryRefusal::ManifestChanged);
        }
    }
    repo_check_batches(
        &json!({
            "assignments":children.iter().map(|child| child.assignment).collect::<Vec<_>>(),
            "batches":[batch],
        }),
        project,
        true,
        0,
    )
    .map_err(|_| RetryRefusal::ManifestChanged)?;

    Ok(children
        .iter()
        .map(|child| plan_assignment_retry(principal, project, child))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_repo_core::{
        repo_batch_assignment_id, repo_batch_identity, repo_batch_requests_derive,
    };

    const PROJECT: &str = "/owned/project";

    struct Fixture {
        assignment: Value,
        binding: Value,
        conversation: Value,
        source: Value,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                assignment: json!({
                    "id":"job","request":{
                        "projectPath":PROJECT,"coordinatorId":"lead","recipientId":"worker",
                        "authorizationSource":{"conversationId":"lead","turnId":"human-input","projectionRevision":3},
                        "brief":"Identify the tradeoffs","model":"catalog-model",
                        "budget":{"maxTokens":800,"maxModelRequests":1,"deadline":160.0}
                    },
                    "grant":{"subject":"human-key","tenant":"tenant-1","owner":4,"revision":2,
                        "bindingRevision":8,"lifecycleVersion":1,"revoked":false,"createdAt":100.0},
                    "execution":null,"review":null,"modelAttempts":[]
                }),
                binding: json!({
                    "projectPath":PROJECT, "conversationId":"lead", "availability":"available", "revision":8
                }),
                conversation: json!({"user_id":4,"settings":{"projectPath":PROJECT},"rev":12}),
                source: json!({"conversationId":"lead","turnId":"human-input","actor":"human",
                    "projectionRevision":3,"status":"completed","currentAttemptId":null,"user_id":4}),
            }
        }

        fn conversation<'a>(&'a self, id: &'a str) -> OwnedConversation<'a> {
            OwnedConversation {
                id,
                owner: 4,
                canonical_project: PROJECT,
                metadata: &self.conversation,
                last_stop_seconds: None,
            }
        }

        fn candidate(&self) -> AssignmentRetry<'_> {
            AssignmentRetry {
                id: self.assignment["id"].as_str().unwrap(),
                record_version: 23,
                assignment: &self.assignment,
                evidence: RetryEvidence {
                    binding: &self.binding,
                    coordinator: self.conversation("lead"),
                    recipient: self
                        .conversation(self.assignment["request"]["recipientId"].as_str().unwrap()),
                    source_turn: &self.source,
                    source_owner: 4,
                    dependencies: &[],
                    now_seconds: 110.0,
                },
            }
        }
    }

    fn owner() -> RetryPrincipal<'static> {
        RetryPrincipal {
            owner: 4,
            tenant: Some("tenant-1"),
            human: true,
            chat_scope: true,
        }
    }

    #[test]
    fn retry_admission_freezes_existing_limits_and_durable_witnesses() {
        let fixture = Fixture::new();
        let RetryPlan::Admit(admission) =
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()).unwrap()
        else {
            panic!("ready grant should return an admission draft");
        };
        assert_eq!(admission.command_id(), "project-dispatch:job");
        assert_eq!(
            admission.native_birth_payload(),
            Some(json!({
                "user_id":4,"conversation_id":"worker","command_id":"project-dispatch:job",
                "dispatch_mode":"project_dispatch_birth_v1","expected_conversation_revision":12,
                "project_birth":{"project_path":PROJECT,"tenant":"tenant-1","assignment_id":"job","assignment_version":23}
            }))
        );
        assert_eq!(admission.assignment_record_version(), 23);
        assert_eq!(admission.recipient_revision(), 12);
        assert_eq!(admission.admission()["revision"], 2);
        assert_eq!(
            admission.assignment()["request"]["budget"]["maxModelRequests"],
            1
        );
        assert_eq!(
            admission.source_turn_witness(),
            &json!({
                "conversation_id":"lead","turn_id":"human-input","attempt_id":"",
                "projection_revision":3,"status":"completed"
            })
        );
    }

    #[test]
    fn owner_tenant_scope_and_human_identity_all_fence_the_retry() {
        let fixture = Fixture::new();
        for actor in [
            RetryPrincipal {
                owner: 5,
                ..owner()
            },
            RetryPrincipal {
                tenant: None,
                ..owner()
            },
            RetryPrincipal {
                human: false,
                ..owner()
            },
            RetryPrincipal {
                chat_scope: false,
                ..owner()
            },
        ] {
            assert_eq!(
                plan_assignment_retry(actor, PROJECT, &fixture.candidate()),
                Err(RetryRefusal::Forbidden)
            );
        }
    }

    #[test]
    fn revision_stop_source_and_deadline_changes_refuse_admission() {
        let mut fixture = Fixture::new();
        fixture.binding["revision"] = json!(9);
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()),
            Err(RetryRefusal::BindingChanged)
        );
        fixture.binding["revision"] = json!(8);
        let mut target = fixture.candidate();
        target.evidence.recipient.last_stop_seconds = Some(100.0);
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &target),
            Err(RetryRefusal::Stopped)
        );
        let mut target = fixture.candidate();
        target.evidence.now_seconds = 160.0;
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &target),
            Err(RetryRefusal::Expired)
        );
        fixture.source["actor"] = json!("virtual_user");
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()),
            Err(RetryRefusal::SourceChanged)
        );
        fixture.source["actor"] = json!("human");
        fixture.source["projectionRevision"] = json!(4);
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()),
            Err(RetryRefusal::SourceChanged)
        );
        fixture.assignment["request"]["authorizationSource"]["steerId"] = json!("steer");
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()),
            Err(RetryRefusal::RequiresSpecializedAdmission)
        );
    }

    #[test]
    fn dependency_readiness_only_defers_unborn_assignments_but_withdrawal_applies_to_both() {
        let mut fixture = Fixture::new();
        let exact = json!({"assignmentId":"prerequisite","grantRevision":1,"resultRevision":3});
        fixture.assignment["request"]["dependencies"] = json!([exact]);
        let stale = [
            json!({"reference":{"assignmentId":"prerequisite","grantRevision":1,"resultRevision":2},"status":"ready"}),
        ];
        let mut target = fixture.candidate();
        target.evidence.dependencies = &stale;
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &target),
            Ok(RetryPlan::Deferred)
        );
        fixture.assignment["execution"] =
            json!({"turnId":"settled-turn","attemptId":"old-attempt"});
        let mut target = fixture.candidate();
        target.evidence.dependencies = &stale;
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &target),
            Ok(RetryPlan::Existing(fixture.assignment["execution"].clone()))
        );
        let withdrawn = [json!({"reference":exact,"status":"invalid","reason":"stopped"})];
        target.evidence.dependencies = &withdrawn;
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &target),
            Err(RetryRefusal::Stopped)
        );
        fixture.assignment["grant"]["revoked"] = json!(true);
        assert_eq!(
            plan_assignment_retry(owner(), PROJECT, &fixture.candidate()),
            Err(RetryRefusal::Revoked)
        );
    }

    #[test]
    fn batch_checks_frozen_members_before_projecting_independent_children() {
        let batch_id = repo_batch_identity("dispatch-test", PROJECT, "command").unwrap();
        let mut first = Fixture::new();
        let mut second = Fixture::new();
        let manifest = json!({
            "projectPath":PROJECT,"coordinatorId":"lead",
            "authorizationSource":first.assignment["request"]["authorizationSource"],
            "objective":"Compare results","budget":{"maxTokens":1600,"maxModelRequests":2,"deadline":160.0},
            "workers":[
                {"recipientId":"worker-one","brief":"First side","model":"catalog-model",
                    "budget":{"maxTokens":800,"maxModelRequests":1,"deadline":160.0}},
                {"recipientId":"worker-two","brief":"Second side","model":"catalog-model",
                    "budget":{"maxTokens":800,"maxModelRequests":1,"deadline":160.0}}
            ]
        });
        let requests = repo_batch_requests_derive(&manifest).unwrap();
        first.assignment["id"] = json!(repo_batch_assignment_id(&batch_id, 0).unwrap());
        second.assignment["id"] = json!(repo_batch_assignment_id(&batch_id, 1).unwrap());
        first.assignment["request"] = requests[0].clone();
        second.assignment["request"] = requests[1].clone();
        let batch = json!({"id":batch_id,"request":manifest,
            "assignmentIds":[first.assignment["id"],second.assignment["id"]]});
        let plans = plan_batch_retry(
            owner(),
            PROJECT,
            &batch_id,
            &batch,
            &[first.candidate(), second.candidate()],
        )
        .unwrap();
        assert!(plans
            .into_iter()
            .all(|plan| matches!(plan, Ok(RetryPlan::Admit(_)))));
        assert_eq!(
            plan_batch_retry(
                owner(),
                PROJECT,
                &batch_id,
                &batch,
                &[second.candidate(), first.candidate()]
            ),
            Err(RetryRefusal::ManifestChanged)
        );
        second.assignment["request"]["brief"] = json!("Changed after approval");
        assert_eq!(
            plan_batch_retry(
                owner(),
                PROJECT,
                &batch_id,
                &batch,
                &[first.candidate(), second.candidate()]
            ),
            Err(RetryRefusal::ManifestChanged)
        );
        second.assignment["grant"]["owner"] = json!(5);
        assert_eq!(
            plan_batch_retry(
                owner(),
                PROJECT,
                &batch_id,
                &batch,
                &[first.candidate(), second.candidate()]
            ),
            Err(RetryRefusal::Forbidden)
        );
    }
}
