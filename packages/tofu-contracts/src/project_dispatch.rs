//! Shared evidence checks for reviewed text prerequisites of a consultation.
//! Callers supply rows from the selected owner-scoped repository.

use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

pub const STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
pub const CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
pub const LEGACY_NAMESPACE: &str = "project.dispatch.v1";
pub const SEGMENTED_GRANTS_CAPABILITY: &str = "projectConsultationSegmentedGrants";
pub const SEGMENTED_GRANTS_WORKER: &str = "project_segmented_grants";
pub const SEGMENTED_GRANT_CONFIG: &str = "_projectSegmentedGrant";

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
pub fn text_references<'a>(request: &'a Value, assignment_id: &str) -> Option<&'a [Value]> {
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
            reference
                .as_object()
                .is_some_and(|fields| fields.len() == 3)
                && reference["assignmentId"].as_str().is_some_and(|id| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id != assignment_id
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
                        && ids.insert(id)
                })
                && ["grantRevision", "resultRevision"].iter().all(|field| {
                    reference[*field]
                        .as_u64()
                        .is_some_and(|revision| revision > 0)
                })
        })
        .then_some(references)
}

pub struct DependencyScope<'a> {
    pub owner: u64,
    pub tenant: &'a Value,
    pub project: &'a str,
}

struct TextEvidence<'a> {
    pub assignment: &'a Value,
    pub attempt: &'a Value,
    pub turn: &'a Value,
    pub binding: &'a Value,
    pub stopped: bool,
    pub participants_valid: bool,
}

#[derive(Default)]
pub struct TextDependency {
    pub assignment: Value,
    pub attempt: Value,
    pub turn: Value,
    pub stopped: bool,
    pub participants_valid: bool,
}

/// Traverse the immutable graph while reading each assignment at most once.
pub struct TextDependencyGraph {
    root: String,
    references: Vec<Value>,
    pending: Vec<String>,
    discovered: HashSet<String>,
    nodes: HashMap<String, TextDependency>,
    exceeded: bool,
}

impl TextDependencyGraph {
    pub fn new(root: &Value) -> Option<Self> {
        let id = root["id"].as_str()?;
        let references = text_references(&root["request"], id)?;
        let mut graph = Self {
            root: id.to_owned(),
            references: references.to_vec(),
            pending: Vec::new(),
            discovered: HashSet::from([id.to_owned()]),
            nodes: HashMap::new(),
            exceeded: false,
        };
        graph.discover(references);
        Some(graph)
    }

    fn discover(&mut self, references: &[Value]) {
        for reference in references {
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

    pub fn next_assignment(&mut self) -> Option<String> {
        self.pending.pop()
    }

    pub fn add(&mut self, id: String, node: TextDependency, scope: &DependencyScope<'_>) {
        if row_in_scope(&node.assignment, &id, scope) {
            if let Some(references) = text_references(&node.assignment["request"], &id) {
                self.discover(references);
            }
        }
        self.nodes.insert(id, node);
    }

    pub fn states(&self, scope: &DependencyScope<'_>, binding: &Value) -> Vec<Value> {
        self.references
            .iter()
            .map(|reference| {
                let mut ancestors = HashSet::from([self.root.as_str()]);
                let mut checked = HashSet::new();
                let mut state = self.edge(scope, binding, reference, &mut ancestors, &mut checked);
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
        ancestors: &mut HashSet<&'a str>,
        checked: &mut HashSet<(&'a str, u64, u64)>,
    ) -> Value {
        let id = reference["assignmentId"]
            .as_str()
            .expect("validated reference ID");
        let key = (
            id,
            reference["grantRevision"].as_u64().unwrap(),
            reference["resultRevision"].as_u64().unwrap(),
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
        let mut state = text_state(
            scope,
            reference,
            &TextEvidence {
                assignment: &node.assignment,
                attempt: &node.attempt,
                turn: &node.turn,
                binding,
                stopped: node.stopped,
                participants_valid: node.participants_valid,
            },
        );
        if !row_in_scope(&node.assignment, id, scope) {
            return state;
        }
        let Some(children) = text_references(&node.assignment["request"], id) else {
            return predominant(state, unknown(reference));
        };
        ancestors.insert(id);
        for child in children {
            state = predominant(state, self.edge(scope, binding, child, ancestors, checked));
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

#[cfg(test)]
mod tests {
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
        let mut graph = TextDependencyGraph::new(&root).unwrap();
        let scope = DependencyScope {
            owner: 1,
            tenant: &Value::Null,
            project: "/scope",
        };
        assert_eq!(graph.next_assignment().as_deref(), Some("middle"));
        graph.add(
            "middle".into(),
            TextDependency {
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
            TextDependency {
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
    fn unavailable_or_revised_results_defer_only_unborn_assignments() {
        for state in ["unknown", "waiting_review", "invalid"] {
            let states = [json!({"status":state,"reason":"result_changed"})];
            assert!(!dependency_states_permit(&states, false));
            assert!(dependency_states_permit(&states, true));
        }
    }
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

fn text_state(
    scope: &DependencyScope<'_>,
    reference: &Value,
    evidence: &TextEvidence<'_>,
) -> Value {
    let TextEvidence {
        assignment,
        attempt,
        turn,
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
    // The consultation worker fences one paid occurrence and admits zero
    // tools. That receipt makes a text result independent of delivery state.
    let Some([usage]) = assignment["modelAttempts"].as_array().map(Vec::as_slice) else {
        return state("unknown", "evidence_unavailable");
    };
    let admission = json!({
        "version":1,"owner":scope.owner,"tenant":scope.tenant,"projectPath":scope.project,
        "assignmentId":reference["assignmentId"],"revision":reference["grantRevision"],
        "recipientId":request["recipientId"],
    });
    if attempt["config"][ADMISSION] != admission
        || !attempt["config"][CONSULTATION].is_string()
        || attempt["config"]["executionLimits"]["max_tool_calls"] != 0
        || usage["phase"] != "settled"
        || usage["usage_complete"] != true
        || usage["root_task_id"] != attempt["taskId"]
        || usage["attempt_task_id"] != attempt["taskId"]
    {
        return state("unknown", "evidence_unavailable");
    }
    if turn["currentAttemptId"] != attempt["attemptId"] || turn["status"] != "completed" {
        return state("invalid", "result_changed");
    }
    let (status, reason) = check_dependency_evidence(assignment, attempt, turn, true, false);
    let revision = json!(result_revision(turn));
    let (status, reason) = evaluate_dependency_edge(
        assignment,
        reference,
        &status,
        &reason,
        &revision,
        false,
        &Value::Null,
        &Value::Null,
        scope.owner as i64,
        &Value::Null,
        "",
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
