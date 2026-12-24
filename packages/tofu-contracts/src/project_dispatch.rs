//! Shared evidence checks for reviewed text prerequisites of a consultation.
//! Callers supply rows from the selected owner-scoped repository.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
pub const CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
pub const LEGACY_NAMESPACE: &str = "project.dispatch.v1";
pub const SEGMENTED_GRANTS_CAPABILITY: &str = "projectConsultationSegmentedGrants";
pub const SCOPE_WRITES_CAPABILITY: &str = "projectScopeChangesWrite";
pub const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
pub const RESPONSIBILITIES_NAMESPACE: &str = "project.responsibilities.v1";
pub const LINKED_REWORK_CAPABILITY: &str = "projectConsultationLinkedRework";
pub const LINKED_REWORK_CONFIG: &str = "_projectLinkedRework";
pub const SEGMENTED_GRANTS_WORKER: &str = "project_segmented_grants";
pub const SEGMENTED_GRANT_CONFIG: &str = "_projectSegmentedGrant";

/// Canonical `project.dispatch.head.state` object keys shared across
/// `tofu-front-host` (`project_dispatch_service`) and `tofu-core-rs`
/// (`autonomy_dag_tools`, `router_channel_watchdog`).
pub const HEAD_KEY_DAG_PUMP: &str = "dagPump";
pub const HEAD_KEY_PENDING_DISPATCH_EFFECTS: &str = "pendingDispatchEffects";
pub const HEAD_KEY_PROJECT_LIFECYCLE: &str = "projectLifecycle";
pub const HEAD_KEY_LAST_DIRECTIVE_ID: &str = "lastDirectiveId";

/// Typed view over `project.dispatch.head.state` preserving unknown keys
/// losslessly via `#[serde(flatten)]` for forward-compatible schema evolution.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProjectDispatchHeadState {
    #[serde(rename = "dagPump", default, skip_serializing_if = "Option::is_none")]
    pub dag_pump: Option<Value>,
    #[serde(
        rename = "pendingDispatchEffects",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pending_dispatch_effects: Vec<String>,
    #[serde(
        rename = "projectLifecycle",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub project_lifecycle: Option<Value>,
    #[serde(
        rename = "lastDirectiveId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_directive_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ProjectDispatchHeadState {
    /// Parse a head-state JSON object losslessly, defaulting cleanly if fields
    /// are absent or malformed on legacy rows.
    pub fn from_map(map: &Map<String, Value>) -> Self {
        serde_json::from_value(Value::Object(map.clone())).unwrap_or_else(|_| Self {
            dag_pump: map.get(HEAD_KEY_DAG_PUMP).cloned(),
            pending_dispatch_effects: map
                .get(HEAD_KEY_PENDING_DISPATCH_EFFECTS)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            project_lifecycle: map.get(HEAD_KEY_PROJECT_LIFECYCLE).cloned(),
            last_directive_id: map
                .get(HEAD_KEY_LAST_DIRECTIVE_ID)
                .and_then(Value::as_str)
                .map(str::to_owned),
            extra: map
                .iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        HEAD_KEY_DAG_PUMP
                            | HEAD_KEY_PENDING_DISPATCH_EFFECTS
                            | HEAD_KEY_PROJECT_LIFECYCLE
                            | HEAD_KEY_LAST_DIRECTIVE_ID
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        })
    }

    /// Convert back to a canonical JSON object map for `project.dispatch.commit`.
    pub fn into_map(self) -> Map<String, Value> {
        let mut out = self.extra;
        if let Some(dag_pump) = self.dag_pump {
            out.insert(HEAD_KEY_DAG_PUMP.to_owned(), dag_pump);
        }
        if !self.pending_dispatch_effects.is_empty() {
            out.insert(
                HEAD_KEY_PENDING_DISPATCH_EFFECTS.to_owned(),
                json!(self.pending_dispatch_effects),
            );
        }
        if let Some(project_lifecycle) = self.project_lifecycle {
            out.insert(HEAD_KEY_PROJECT_LIFECYCLE.to_owned(), project_lifecycle);
        }
        if let Some(last_directive_id) = self.last_directive_id {
            out.insert(
                HEAD_KEY_LAST_DIRECTIVE_ID.to_owned(),
                Value::String(last_directive_id),
            );
        }
        out
    }

    /// Return the monotonic `dagRevision` counter from `dagPump`, if present.
    pub fn dag_revision(&self) -> u64 {
        self.dag_pump
            .as_ref()
            .and_then(|pump| pump.get("dagRevision"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }
}

/// The coordination record envelope owns its revision. Early projected
/// bindings carry the same revision and may explicitly mark unavailability.
pub fn coordination_binding_epoch(binding: &Value, version: u64) -> Option<u64> {
    if version == 0 || !binding.is_object() {
        return None;
    }
    match binding.get("revision") {
        Some(revision) => revision.as_u64().filter(|revision| *revision > 0),
        None => Some(version),
    }
}

pub fn coordination_binding_matches(
    binding: &Value,
    version: u64,
    owner: u64,
    project: &str,
    coordinator: &str,
    expected: &Value,
) -> bool {
    coordination_binding_epoch(binding, version).is_some_and(|epoch| expected == epoch)
        && binding.get("user_id").is_none_or(|user| user == owner)
        && binding["projectPath"] == project
        && binding["conversationId"] == coordinator
        && binding
            .get("availability")
            .is_none_or(|availability| availability == "available")
}

/// A cancellation-only job is admitted for an already withdrawn grant. It
/// can settle the same staged Attempt even when prerequisites have changed.
pub fn queue_grant_matches(grant: &Value, admission: &Value, cancel_only: bool) -> bool {
    let Some(version) = grant["revision"].as_u64() else {
        return false;
    };
    let Some(admitted) = admission["revision"].as_u64() else {
        return false;
    };
    grant["revoked"] == cancel_only
        && if cancel_only {
            version > admitted
        } else {
            version == admitted
        }
}

/// The native consultation executor accepts legacy implicit scope and the
/// explicit consult profile with no tool, file, or MCP permissions.
pub fn tool_free_consultation_profile(profile: &Value) -> bool {
    if profile.is_null() {
        return true;
    }
    let Some(fields) = profile.as_object() else {
        return false;
    };
    let empty = |value: &Value| value.as_array().is_some_and(Vec::is_empty);
    profile["mode"] == "consult"
        && ["tools", "readPaths", "writePaths"]
            .iter()
            .all(|field| empty(&profile[field]))
        && fields.iter().all(|(field, value)| match field.as_str() {
            "mode" | "tools" | "readPaths" | "writePaths" => true,
            "maxToolCalls" => value.as_f64() == Some(0.0),
            "mcpServers" => empty(value),
            _ => false,
        })
}

/// Exact retired grant association required to publish a cancellation-only job.
pub struct ScopeCancellation<'a> {
    pub owner: u64,
    pub tenant: &'a Value,
    pub project: &'a str,
    pub assignment: &'a str,
    pub recipient: &'a str,
    pub turn: &'a str,
    pub attempt: &'a str,
}

impl ScopeCancellation<'_> {
    pub fn authorizes(&self, scope: &Value, change_id: &str, assignment: &Value) -> bool {
        let tenant = self.tenant.as_str().unwrap_or_default();
        let owned = |row: &Value| {
            row["owner"] == self.owner
                && (row["tenant"].is_null() || row["tenant"].is_string())
                && row["tenant"].as_str().unwrap_or_default() == tenant
        };
        let execution = json!({"turnId":self.turn,"attemptId":self.attempt});
        scope["changeId"] == change_id
            && scope["request"]["projectPath"] == self.project
            && owned(scope)
            && assignment["id"] == self.assignment
            && assignment["request"]["projectPath"] == self.project
            && assignment["request"]["recipientId"] == self.recipient
            && assignment["execution"] == execution
            && owned(&assignment["grant"])
            && assignment["grant"]["revoked"] == true
            && scope["revocations"].as_array().is_some_and(|revocations| {
                revocations.iter().any(|entry| {
                    entry["assignmentId"] == self.assignment
                        && entry["recipientId"] == self.recipient
                        && entry["execution"] == execution
                        && entry["revokedRevision"] == assignment["grant"]["revision"]
                })
            })
    }
}

/// A dispatch document resolved by its public identity. Keep the envelope when
/// updating a segmented record so its sequence and other index evidence survive.
#[derive(Debug)]
pub struct DispatchDocument {
    pub storage_id: String,
    pub version: u64,
    value: Value,
    segmented: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DispatchDocumentError {
    Invalid,
    Duplicate,
}

impl DispatchDocument {
    pub fn resolve(
        id: &str,
        segmented_id: &str,
        direct: Option<(Value, u64)>,
        segmented: Option<(Value, u64)>,
    ) -> Result<Option<Self>, DispatchDocumentError> {
        let (value, version, storage_id, segmented) = match (direct, segmented) {
            (Some(_), Some(_)) => return Err(DispatchDocumentError::Duplicate),
            (Some((value, version)), None) => (value, version, id, false),
            (None, Some((value, version))) => (value, version, segmented_id, true),
            (None, None) => return Ok(None),
        };
        let document = Self {
            storage_id: storage_id.to_owned(),
            version,
            value,
            segmented,
        };
        if document.version == 0
            || document.record()["id"].as_str() != Some(id)
            || (segmented && document.sequence().is_none())
            || (!segmented && document.value.get("record").is_some())
        {
            return Err(DispatchDocumentError::Invalid);
        }
        Ok(Some(document))
    }

    pub fn resolve_envelopes(
        id: &str,
        segmented_id: &str,
        direct: Value,
        segmented: Value,
    ) -> Result<Option<Self>, DispatchDocumentError> {
        fn decode(mut envelope: Value) -> Result<Option<(Value, u64)>, DispatchDocumentError> {
            if envelope.is_null() {
                return Ok(None);
            }
            let version = envelope["version"]
                .as_u64()
                .ok_or(DispatchDocumentError::Invalid)?;
            let value = envelope
                .as_object_mut()
                .and_then(|envelope| envelope.remove("value"))
                .ok_or(DispatchDocumentError::Invalid)?;
            Ok(Some((value, version)))
        }
        Self::resolve(id, segmented_id, decode(direct)?, decode(segmented)?)
    }

    pub fn is_segmented(&self) -> bool {
        self.segmented
    }

    pub fn sequence(&self) -> Option<u64> {
        self.value["sequence"]
            .as_u64()
            .filter(|sequence| *sequence > 0)
    }

    pub fn record(&self) -> &Value {
        if self.segmented {
            &self.value["record"]
        } else {
            &self.value
        }
    }

    pub fn record_mut(&mut self) -> &mut Value {
        if self.segmented {
            &mut self.value["record"]
        } else {
            &mut self.value
        }
    }

    pub fn stored_value(&self) -> &Value {
        &self.value
    }

    pub fn into_record(mut self) -> Value {
        if self.segmented {
            self.value["record"].take()
        } else {
            self.value
        }
    }
}

/// Effects can use a segmented grant once the owning cutover published it.
pub fn segmented_ready(head: &Value) -> bool {
    head["format"] == STORAGE_FORMAT
        && head["state"]["format"] == CUTOVER_FORMAT
        && head["state"]["phase"] == "ready"
}

// $defs.dependencies.maxItems in contracts/project_dispatch_v1.schema.json.
const MAX_DEPENDENCIES: usize = 8;
// limits.assignmentsPerProject in the same contract bounds a reachable graph.
const MAX_REACHABLE_ASSIGNMENTS: usize = 128;
const CONSULTATION: &str = "_projectConsultationV1";
const ADMISSION: &str = "_projectDispatchAdmission";

// historyPage.assignments.maxItems in contracts/project_dispatch_v1.schema.json.
pub const HISTORY_PAGE_ROWS: usize = 32;

/// Text prerequisites use a review and a result revision. A checkpoint
/// reference also requires delivery and workspace evidence.
pub fn dependency_references<'a>(request: &'a Value, assignment_id: &str) -> Option<&'a [Value]> {
    let references = match request.get("dependencies") {
        None => return Some(&[]),
        Some(value) => value.as_array()?.as_slice(),
    };
    if references.len() > MAX_DEPENDENCIES {
        return None;
    }
    let mut ids = std::collections::HashSet::new();
    references
        .iter()
        .all(|reference| {
            valid_dependency_reference(reference, assignment_id)
                && reference["assignmentId"]
                    .as_str()
                    .is_some_and(|id| ids.insert(id))
        })
        .then_some(references)
}

fn valid_dependency_reference(reference: &Value, assignment_id: &str) -> bool {
    reference
        .as_object()
        .is_some_and(|fields| match fields.get("checkpointSha") {
            None => fields.len() == 3,
            Some(checkpoint) => {
                fields.len() == 4
                    && checkpoint.as_str().is_some_and(|sha| {
                        matches!(sha.len(), 40 | 64)
                            && sha
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
            }
        })
        && reference["assignmentId"].as_str().is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id != assignment_id
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        })
        && ["grantRevision", "resultRevision"].iter().all(|field| {
            reference[*field]
                .as_u64()
                .is_some_and(|revision| revision > 0)
        })
}

pub fn rework_reference<'a>(
    request: &'a Value,
    assignment_id: &str,
) -> Result<Option<&'a Value>, &'static str> {
    let Some(reference) = request
        .get("reworkOf")
        .filter(|reference| !reference.is_null())
    else {
        return Ok(None);
    };
    if reference.get("checkpointSha").is_some()
        || !valid_dependency_reference(reference, assignment_id)
        || dependency_references(request, assignment_id).is_none_or(|references| {
            references
                .iter()
                .any(|dependency| dependency["assignmentId"] == reference["assignmentId"])
        })
    {
        return Err("Invalid linked rework reference");
    }
    Ok(Some(reference))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ReviewRequirement {
    Accept,
    Rework,
}

fn review_requirements<'a>(
    request: &'a Value,
    id: &str,
) -> Option<Vec<(&'a Value, ReviewRequirement)>> {
    let mut references = dependency_references(request, id)?
        .iter()
        .map(|reference| (reference, ReviewRequirement::Accept))
        .collect::<Vec<_>>();
    references.extend(
        rework_reference(request, id)
            .ok()?
            .map(|reference| (reference, ReviewRequirement::Rework)),
    );
    Some(references)
}

pub struct DependencyScope<'a> {
    pub owner: u64,
    pub tenant: &'a Value,
    pub project: &'a str,
}

struct DependencyEvidence<'a> {
    pub assignment: &'a Value,
    pub attempt: &'a Value,
    pub turn: &'a Value,
    pub workspace: &'a Value,
    pub binding: &'a Value,
    pub stopped: bool,
    pub participants_valid: bool,
}

#[derive(Default)]
pub struct ProjectDependency {
    pub assignment: Value,
    pub attempt: Value,
    pub turn: Value,
    pub workspace: Value,
    pub stopped: bool,
    pub participants_valid: bool,
}

/// Traverse the immutable graph while reading each assignment at most once.
pub struct ProjectDependencyGraph {
    root: String,
    references: Vec<(Value, ReviewRequirement)>,
    pending: Vec<String>,
    discovered: HashSet<String>,
    nodes: HashMap<String, ProjectDependency>,
    exceeded: bool,
}

impl ProjectDependencyGraph {
    pub fn new(root: &Value) -> Option<Self> {
        let id = root["id"].as_str()?;
        let references = review_requirements(&root["request"], id)?;
        let mut graph = Self {
            root: id.to_owned(),
            references: references
                .iter()
                .map(|(reference, review)| ((*reference).clone(), *review))
                .collect(),
            pending: Vec::new(),
            discovered: HashSet::from([id.to_owned()]),
            nodes: HashMap::new(),
            exceeded: false,
        };
        graph.discover(&references);
        Some(graph)
    }

    fn discover(&mut self, references: &[(&Value, ReviewRequirement)]) {
        for (reference, _) in references {
            let id = reference["assignmentId"]
                .as_str()
                .expect("validated reference ID");
            if self.discovered.contains(id) {
                continue;
            }
            if self.discovered.len() == MAX_REACHABLE_ASSIGNMENTS {
                self.exceeded = true;
                continue;
            }
            self.discovered.insert(id.to_owned());
            self.pending.push(id.to_owned());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.references.is_empty()
    }

    pub fn next_assignment(&mut self) -> Option<String> {
        self.pending.pop()
    }

    pub fn add(&mut self, id: String, node: ProjectDependency, scope: &DependencyScope<'_>) {
        if row_in_scope(&node.assignment, &id, scope) {
            if let Some(references) = review_requirements(&node.assignment["request"], &id) {
                self.discover(&references);
            }
        }
        self.nodes.insert(id, node);
    }

    pub fn states(&self, scope: &DependencyScope<'_>, binding: &Value) -> Vec<Value> {
        self.references
            .iter()
            .map(|(reference, required_review)| {
                let mut ancestors = HashSet::from([self.root.as_str()]);
                let mut checked = HashSet::new();
                let mut state = self.edge(
                    scope,
                    binding,
                    reference,
                    *required_review,
                    &mut ancestors,
                    &mut checked,
                );
                if self.exceeded && state["status"] == "ready" {
                    state = unknown(reference);
                }
                state["reference"] = reference.clone();
                state
            })
            .collect()
    }

    fn edge<'a>(
        &'a self,
        scope: &DependencyScope<'_>,
        binding: &Value,
        reference: &'a Value,
        required_review: ReviewRequirement,
        ancestors: &mut HashSet<&'a str>,
        checked: &mut HashSet<(&'a str, u64, u64, Option<&'a str>, ReviewRequirement)>,
    ) -> Value {
        let Some(id) = reference["assignmentId"].as_str() else {
            return unknown(reference);
        };
        let (Some(grant_revision), Some(result_revision)) = (
            reference["grantRevision"].as_u64(),
            reference["resultRevision"].as_u64(),
        ) else {
            return unknown(reference);
        };
        let key = (
            id,
            grant_revision,
            result_revision,
            reference["checkpointSha"].as_str(),
            required_review,
        );
        if ancestors.contains(id) {
            return unknown(reference);
        }
        if !checked.insert(key) {
            return json!({"reference":reference,"status":"ready","reason":"ready"});
        }
        let Some(node) = self.nodes.get(id) else {
            return unknown(reference);
        };
        let mut state = dependency_state(
            scope,
            reference,
            required_review,
            &DependencyEvidence {
                assignment: &node.assignment,
                attempt: &node.attempt,
                turn: &node.turn,
                workspace: &node.workspace,
                binding,
                stopped: node.stopped,
                participants_valid: node.participants_valid,
            },
        );
        if !row_in_scope(&node.assignment, id, scope) {
            return state;
        }
        let Some(children) = review_requirements(&node.assignment["request"], id) else {
            return predominant(state, unknown(reference));
        };
        ancestors.insert(id);
        for (child, review) in children {
            state = predominant(
                state,
                self.edge(scope, binding, child, review, ancestors, checked),
            );
        }
        ancestors.remove(id);
        state
    }
}

fn unknown(reference: &Value) -> Value {
    json!({"reference":reference,"status":"unknown","reason":"evidence_unavailable"})
}

fn predominant(left: Value, right: Value) -> Value {
    let priority = |state: &Value| match (state["status"].as_str(), state["reason"].as_str()) {
        (Some("invalid"), Some("revoked" | "stopped")) => 5,
        (Some("invalid"), _) => 4,
        (Some("unknown"), _) => 3,
        (Some("waiting_review"), _) => 2,
        (Some("waiting_delivery"), _) => 1,
        _ => 0,
    };
    if priority(&right) > priority(&left) {
        right
    } else {
        left
    }
}

fn row_in_scope(row: &Value, id: &str, scope: &DependencyScope<'_>) -> bool {
    row["id"] == id
        && row["grant"]["owner"] == scope.owner
        && row["grant"].get("tenant") == Some(scope.tenant)
        && row["request"]["projectPath"] == scope.project
}

/// A historical linked Attempt requires a live predecessor until birth evidence is present.
pub fn dependency_evidence_consumed(request: &Value, config: &Value) -> bool {
    request["reworkOf"].is_null() || config[LINKED_REWORK_CONFIG] == true
}

/// After birth, missing or changed evidence cannot undo consumed inputs.
/// A withdrawal still fences the dependent's next execution admission.
pub fn dependency_states_permit(states: &[Value], born: bool) -> bool {
    states.iter().all(|state| {
        if born {
            !matches!(state["reason"].as_str(), Some("revoked" | "stopped"))
        } else {
            state["status"] == "ready"
        }
    })
}

/// Use the content revision for every result reference, including older
/// Turns that expose an offset from the display projection revision.
pub fn result_revision(turn: &Value) -> Option<u64> {
    turn["modelContextRevision"].as_u64().or_else(|| {
        turn["projectionRevision"]
            .as_u64()?
            .checked_sub(turn["_modelContextDisplayOffset"].as_u64().unwrap_or(0))
    })
}

fn dependency_state(
    scope: &DependencyScope<'_>,
    reference: &Value,
    required_review: ReviewRequirement,
    evidence: &DependencyEvidence<'_>,
) -> Value {
    let DependencyEvidence {
        assignment,
        attempt,
        turn,
        workspace,
        binding,
        stopped,
        participants_valid,
    } = evidence;
    let state =
        |status: &str, reason: &str| json!({"reference":reference,"status":status,"reason":reason});
    if assignment.is_null() {
        return state("unknown", "evidence_unavailable");
    }
    let grant = &assignment["grant"];
    let request = &assignment["request"];
    if !row_in_scope(
        assignment,
        reference["assignmentId"].as_str().unwrap_or_default(),
        scope,
    ) {
        return state("invalid", "dependency_changed");
    }
    if grant["revoked"] == true {
        return state("invalid", "revoked");
    }
    if grant["revoked"] != false || grant["revision"] != reference["grantRevision"] {
        return state("invalid", "dependency_changed");
    }
    if *stopped {
        return state("invalid", "stopped");
    }
    if !participants_valid
        || binding["projectPath"] != scope.project
        || binding["conversationId"] != request["coordinatorId"]
        || binding["availability"] != "available"
        || binding["revision"] != grant["bindingRevision"]
        || binding["revision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
    {
        return state("invalid", "scope_changed");
    }
    let admission = json!({
        "version":1,"owner":scope.owner,"tenant":scope.tenant,"projectPath":scope.project,
        "assignmentId":reference["assignmentId"],"revision":reference["grantRevision"],
        "recipientId":request["recipientId"],
    });
    let file = request["profile"]["mode"] == "files";
    let task = &attempt["taskId"];
    let settled = |usage: &Value| {
        usage["phase"] == "settled"
            && usage["usage_complete"] == true
            && usage["root_task_id"] == *task
            && usage["attempt_task_id"] == *task
    };
    let model = assignment["modelAttempts"].as_array();
    let complete = if file {
        attempt["config"][crate::project_file_grant::MARKER].is_string()
            && model.is_some_and(|rows| !rows.is_empty() && rows.iter().all(settled))
            && assignment.get("toolAttempts").is_none_or(|calls| {
                calls.as_array().is_some_and(|calls| {
                    calls.iter().all(|call| {
                        call["root_task_id"] == *task
                            && matches!(
                                call["phase"].as_str(),
                                Some("not_entered" | "executor_returned")
                            )
                    })
                })
            })
    } else {
        attempt["config"][CONSULTATION].is_string()
            && attempt["config"]["executionLimits"]["max_tool_calls"] == 0
            && model.is_some_and(|rows| rows.len() == 1 && settled(&rows[0]))
    };
    if attempt["config"][ADMISSION] != admission || !complete {
        return state("unknown", "evidence_unavailable");
    }
    if turn["currentAttemptId"] != attempt["attemptId"] || turn["status"] != "completed" {
        return state("invalid", "result_changed");
    }
    let (status, reason) = check_dependency_evidence(assignment, attempt, turn, true, false);
    let revision = json!(result_revision(turn));
    if required_review == ReviewRequirement::Rework {
        if status != "ready" {
            return state(&status, &reason);
        }
        let review = &assignment["review"];
        if revision != reference["resultRevision"]
            || review["resultRevision"] != reference["resultRevision"]
        {
            return state("invalid", "result_changed");
        }
        if review["decision"] != "rework" {
            return state("invalid", "review_rejected");
        }
        return state("ready", "ready");
    }
    if file != reference["checkpointSha"].is_string() {
        return state("invalid", "checkpoint_changed");
    }
    let delivery = if file {
        let origin = &workspace["origin"];
        let receipt = &origin[crate::assignment_publication::WORKSPACE_PUBLICATION_FIELD];
        if !workspace.is_object()
            || workspace["project_root"] != scope.project
            || workspace["task_id"] != *task
            || origin["delivery"]["taskOutcome"] != "completed"
            || origin["delivery"]["executorTaskId"] != *task
        {
            return state("unknown", "evidence_unavailable");
        }
        let delivered = receipt["phase"] == "delivered"
            && origin["delivery"]["state"] == "delivered"
            && serde_json::from_value::<crate::assignment_publication::WorktreeReceipt>(
                receipt["receipt"].clone(),
            )
            .is_ok_and(|receipt| {
                reference["checkpointSha"] == receipt.checkpoint
                    && origin["delivery"]["headSha"] == receipt.head
            });
        json!({"checkpointSha":origin["delivery"]["checkpointSha"],
            "status":if delivered { "delivered" } else { "pending" }})
    } else {
        Value::Null
    };
    let (status, reason) = evaluate_dependency_edge(
        assignment,
        reference,
        &status,
        &reason,
        &revision,
        file,
        &delivery,
        workspace,
        scope.owner as i64,
        &admission,
        ADMISSION,
    );
    state(&status, &reason)
}

#[allow(clippy::too_many_arguments)]
pub fn check_dependency_evidence(
    row: &Value,
    attempt: &Value,
    turn: &Value,
    owner_ok: bool,
    unsettled_tool: bool,
) -> (String, String) {
    let assoc = match row.get("execution").and_then(Value::as_object) {
        Some(a) => a,
        None => return ("invalid".into(), "result_changed".into()),
    };
    let (att, trn) = match (attempt.as_object(), turn.as_object()) {
        (Some(a), Some(t)) => (a, t),
        _ => return ("unknown".into(), "evidence_unavailable".into()),
    };
    let recipient = row
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .and_then(Value::as_str);
    let assoc_att = assoc.get("attemptId").and_then(Value::as_str);
    let assoc_turn = assoc.get("turnId").and_then(Value::as_str);
    let proj_rev_is_int = trn
        .get("projectionRevision")
        .map(|revision| revision.is_i64() || revision.is_u64())
        .unwrap_or(false);
    if att.get("attemptId").and_then(Value::as_str) != assoc_att
        || att.get("turnId").and_then(Value::as_str) != assoc_turn
        || att.get("conversationId").and_then(Value::as_str) != recipient
        || !att
            .get("taskId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
        || att.get("status").and_then(Value::as_str) != Some("completed")
        || trn.get("turnId").and_then(Value::as_str) != assoc_turn
        || trn.get("conversationId").and_then(Value::as_str) != recipient
        || trn.get("actor").and_then(Value::as_str) != Some("assistant")
        || !proj_rev_is_int
        || !owner_ok
    {
        return ("invalid".into(), "result_changed".into());
    }
    let has_intent = row
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .any(|item| item.get("phase").and_then(Value::as_str) == Some("dispatch_intent"))
        })
        .unwrap_or(false);
    if has_intent || unsettled_tool {
        return ("unknown".into(), "evidence_unavailable".into());
    }
    ("ready".into(), "ready".into())
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_dependency_edge(
    row: &Value,
    reference: &Value,
    ev_status: &str,
    ev_reason: &str,
    turn_rev: &Value,
    files: bool,
    delivery: &Value,
    workspace: &Value,
    owner: i64,
    expected_admission: &Value,
    admission_key: &str,
) -> (String, String) {
    let grant = row.get("grant").and_then(Value::as_object);
    if grant
        .and_then(|g| g.get("revoked"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return ("invalid".into(), "revoked".into());
    }
    if grant.and_then(|g| g.get("revision")) != reference.get("grantRevision") {
        return ("invalid".into(), "dependency_changed".into());
    }
    if ev_status != "ready" {
        return (ev_status.to_owned(), ev_reason.to_owned());
    }
    if Some(turn_rev) != reference.get("resultRevision") {
        return ("invalid".into(), "result_changed".into());
    }
    let review = row.get("review").and_then(Value::as_object);
    if let Some(rev) = review {
        if rev.get("resultRevision") != reference.get("resultRevision") {
            return ("invalid".into(), "result_changed".into());
        }
        if rev.get("decision").and_then(Value::as_str) != Some("accept") {
            return ("invalid".into(), "review_rejected".into());
        }
    }
    let mut origin_map: Option<&Map<String, Value>> = None;
    let mut pub_map: Option<&Map<String, Value>> = None;
    let checkpoint = reference.get("checkpointSha");
    if files {
        let (del_obj, ws_obj) = match (delivery.as_object(), workspace.as_object()) {
            (Some(d), Some(w)) => (d, w),
            _ => return ("unknown".into(), "evidence_unavailable".into()),
        };
        let ws_uid_ok = ws_obj
            .get("user_id")
            .and_then(Value::as_i64)
            .map(|u| u == owner)
            .unwrap_or(false);
        if !ws_uid_ok || ws_obj.get("state").and_then(Value::as_str) == Some("discarded") {
            return ("invalid".into(), "dependency_changed".into());
        }
        let origin = ws_obj.get("origin").and_then(Value::as_object);
        if origin.and_then(|o| o.get(admission_key)) != Some(expected_admission) {
            return ("invalid".into(), "dependency_changed".into());
        }
        if ws_obj.get("checkpoint_sha") != checkpoint || del_obj.get("checkpointSha") != checkpoint
        {
            return ("invalid".into(), "checkpoint_changed".into());
        }
        pub_map = row.get("publication").and_then(Value::as_object);
        if let Some(p) = pub_map {
            if p.get("grantRevision") != reference.get("grantRevision")
                || p.get("resultRevision") != reference.get("resultRevision")
                || p.get("checkpointSha") != checkpoint
            {
                return ("invalid".into(), "checkpoint_changed".into());
            }
        }
        origin_map = origin;
    }
    if review.is_none() {
        return ("waiting_review".into(), "review_required".into());
    }
    if files {
        let receipt = origin_map
            .and_then(|o| o.get("delivery"))
            .and_then(Value::as_object);
        let del_status = delivery.get("status").and_then(Value::as_str);
        if pub_map.is_none()
            || del_status != Some("delivered")
            || receipt.and_then(|r| r.get("checkpointSha")) != checkpoint
        {
            return ("waiting_delivery".into(), "delivery_required".into());
        }
    }
    ("ready".into(), "ready".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn imported_binding_preserves_its_explicit_authorization_epoch() {
        let binding = json!({
            "user_id":11,"projectPath":"/project","conversationId":"lead",
            "availability":"available","revision":8,
        });
        let matches = |binding: &Value, epoch| {
            super::coordination_binding_matches(binding, 1, 11, "/project", "lead", &json!(epoch))
        };
        assert!(matches(&binding, 8));
        assert!(!matches(&binding, 1));
        let mut malformed = binding.clone();
        malformed["revision"] = Value::Null;
        assert!(!matches(&malformed, 1));
        let mut legacy = binding;
        legacy.as_object_mut().unwrap().remove("revision");
        assert!(matches(&legacy, 1));
        legacy["user_id"] = json!(12);
        assert!(!matches(&legacy, 1));
    }

    #[test]
    fn consultation_accepts_only_an_explicit_empty_scope_or_legacy_null() {
        assert!(tool_free_consultation_profile(&Value::Null));
        let profile = json!({"mode":"consult","tools":[],"readPaths":[],"writePaths":[]});
        assert!(tool_free_consultation_profile(&profile));
        let mut explicit_limits = profile.clone();
        explicit_limits["maxToolCalls"] = json!(0);
        explicit_limits["mcpServers"] = json!([]);
        assert!(tool_free_consultation_profile(&explicit_limits));
        for (field, invalid) in [
            ("mode", json!("files")),
            ("tools", json!(["read_file"])),
            ("tools", Value::Null),
            ("readPaths", json!(["src"])),
            ("writePaths", json!(["src"])),
            ("maxToolCalls", json!(1)),
            ("mcpServers", json!(["workspace"])),
            ("extraScope", json!(true)),
        ] {
            let mut widened = profile.clone();
            widened[field] = invalid;
            assert!(!tool_free_consultation_profile(&widened), "{field}");
        }
    }
    #[test]
    fn dispatch_document_keeps_its_storage_address_and_envelope() {
        use super::{DispatchDocument, DispatchDocumentError};
        use serde_json::json;

        let stored = json!({
            "record":{"id":"assignment","execution":null},
            "sequence":4,
            "receiptMetadata":{"retained":true},
        });
        let mut document =
            DispatchDocument::resolve("assignment", "hash", None, Some((stored.clone(), 7)))
                .unwrap()
                .unwrap();
        assert_eq!(document.storage_id, "hash");
        assert_eq!(document.version, 7);
        document.record_mut()["execution"] = json!({"attemptId":"attempt"});
        assert_eq!(document.sequence(), Some(4));
        assert_eq!(
            document.stored_value()["receiptMetadata"],
            stored["receiptMetadata"]
        );
        assert_eq!(document.into_record()["execution"]["attemptId"], "attempt");
        assert_eq!(
            DispatchDocument::resolve(
                "assignment",
                "hash",
                Some((json!({"id":"assignment"}), 7)),
                Some((stored, 7))
            )
            .unwrap_err(),
            DispatchDocumentError::Duplicate,
        );
        assert_eq!(
            DispatchDocument::resolve(
                "assignment",
                "hash",
                None,
                Some((json!({"record":{"id":"other"},"sequence":1}), 7))
            )
            .unwrap_err(),
            DispatchDocumentError::Invalid,
        );
    }
    use super::*;

    fn reference(id: &str) -> Value {
        json!({"assignmentId":id,"grantRevision":1,"resultRevision":2})
    }

    fn assignment(id: &str, after: Option<&str>) -> Value {
        json!({
            "id":id,
            "grant":{"owner":1,"tenant":null,"revision":1,"bindingRevision":4,"revoked":false},
            "request":{"projectPath":"/scope","recipientId":id,"coordinatorId":"lead",
                "dependencies":after.into_iter().map(reference).collect::<Vec<_>>()},
        })
    }

    #[test]
    fn transitive_withdrawal_is_visible_even_when_an_intermediate_result_is_unknown() {
        let root = assignment("root", Some("middle"));
        let mut graph = ProjectDependencyGraph::new(&root).unwrap();
        let scope = DependencyScope {
            owner: 1,
            tenant: &Value::Null,
            project: "/scope",
        };
        assert_eq!(graph.next_assignment().as_deref(), Some("middle"));
        graph.add(
            "middle".into(),
            ProjectDependency {
                assignment: assignment("middle", Some("first")),
                ..Default::default()
            },
            &scope,
        );
        assert_eq!(graph.next_assignment().as_deref(), Some("first"));
        let mut withdrawn = assignment("first", None);
        withdrawn["grant"]["revoked"] = json!(true);
        graph.add(
            "first".into(),
            ProjectDependency {
                assignment: withdrawn,
                ..Default::default()
            },
            &scope,
        );
        assert!(graph.next_assignment().is_none());
        let states = graph.states(&scope, &Value::Null);
        assert_eq!(
            states,
            json!([{"reference":reference("middle"),"status":"invalid","reason":"revoked"}])
                .as_array()
                .unwrap()
                .as_slice()
        );
        assert!(!dependency_states_permit(&states, false));
        assert!(!dependency_states_permit(&states, true));
    }

    #[test]
    fn linked_rework_requires_the_exact_completed_rework_review() {
        let binding = json!({
            "projectPath":"/scope","conversationId":"lead","availability":"available","revision":4
        });
        let scope = DependencyScope {
            owner: 1,
            tenant: &Value::Null,
            project: "/scope",
        };
        let mut root = assignment("root", None);
        root["request"]["reworkOf"] = reference("first");
        let mut predecessor = assignment("first", None);
        predecessor["execution"] = json!({"attemptId":"attempt","turnId":"result"});
        predecessor["modelAttempts"] = json!([{
            "phase":"settled","usage_complete":true,"root_task_id":"task","attempt_task_id":"task"
        }]);
        let attempt = json!({
            "attemptId":"attempt","turnId":"result","conversationId":"first","taskId":"task","status":"completed",
            "config":{
                (ADMISSION):{"version":1,"owner":1,"tenant":null,"projectPath":"/scope",
                    "assignmentId":"first","revision":1,"recipientId":"first"},
                (CONSULTATION):"frozen","executionLimits":{"max_tool_calls":0}
            }
        });
        let turn = json!({
            "turnId":"result","currentAttemptId":"attempt","conversationId":"first","actor":"assistant",
            "status":"completed","projectionRevision":3,"modelContextRevision":2,
        });
        let mut graph_for = |decision, review_revision, revoked| {
            let mut graph = ProjectDependencyGraph::new(&root).unwrap();
            assert_eq!(graph.next_assignment().as_deref(), Some("first"));
            predecessor["review"] = json!({"decision":decision,"resultRevision":review_revision});
            predecessor["grant"]["revoked"] = json!(revoked);
            graph.add(
                "first".to_owned(),
                ProjectDependency {
                    assignment: predecessor.clone(),
                    attempt: attempt.clone(),
                    turn: turn.clone(),
                    workspace: Value::Null,
                    stopped: false,
                    participants_valid: true,
                },
                &scope,
            );
            graph.states(&scope, &binding)
        };
        assert!(dependency_states_permit(
            &graph_for("rework", 2, false),
            false
        ));
        assert!(!dependency_states_permit(
            &graph_for("accept", 2, false),
            false
        ));
        assert!(!dependency_states_permit(
            &graph_for("rework", 3, false),
            false
        ));
        assert!(!dependency_states_permit(
            &graph_for("rework", 2, true),
            true
        ));
        root["request"]["dependencies"] = json!([reference("first")]);
        assert!(ProjectDependencyGraph::new(&root).is_none());
    }

    #[test]
    fn unavailable_or_revised_results_defer_only_unborn_assignments() {
        for state in ["unknown", "waiting_review", "invalid"] {
            let states = [json!({"status":state,"reason":"result_changed"})];
            assert!(!dependency_states_permit(&states, false));
            assert!(dependency_states_permit(&states, true));
        }
    }

    #[test]
    fn head_state_roundtrips_typed_fields_and_preserves_unknown_keys() {
        let mut raw = Map::new();
        raw.insert(HEAD_KEY_DAG_PUMP.into(), json!({"dagRevision": 7}));
        raw.insert(
            HEAD_KEY_PENDING_DISPATCH_EFFECTS.into(),
            json!(["eff-1", "eff-2"]),
        );
        raw.insert(
            HEAD_KEY_PROJECT_LIFECYCLE.into(),
            json!({"state": "active"}),
        );
        raw.insert(HEAD_KEY_LAST_DIRECTIVE_ID.into(), json!("dir-42"));
        raw.insert("futureField".into(), json!({"keep": true}));

        let parsed = ProjectDispatchHeadState::from_map(&raw);
        assert_eq!(parsed.dag_revision(), 7);
        assert_eq!(parsed.pending_dispatch_effects, vec!["eff-1", "eff-2"]);
        assert_eq!(parsed.last_directive_id.as_deref(), Some("dir-42"));
        assert_eq!(
            parsed.extra.get("futureField"),
            Some(&json!({"keep": true}))
        );

        let roundtripped = parsed.into_map();
        assert_eq!(roundtripped, raw);
    }
}
