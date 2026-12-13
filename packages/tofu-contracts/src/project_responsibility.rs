//! Finite responsibility terms and the automation definition they authorize.
//! Storage authorities supply scoped records and commit each mutation.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_responsibility_v1.schema.json"
        ))
        .expect("project responsibility schema")
    })
}

pub struct Allowance {
    pub deadline: f64,
    pub max_runs: u64,
    pub total_tokens: u64,
    pub per_run_tokens: u64,
    pub per_run_seconds: u64,
}

impl Allowance {
    pub fn from_request(request: &Value) -> Option<Self> {
        let allowance = &request["allowance"];
        let budget = &request["assignment"]["budget"];
        let bounded = |value: &Value, schema: &Value| {
            let max = schema["maximum"].as_u64().expect("responsibility maximum");
            value.as_u64().filter(|value| (1..=max).contains(value))
        };
        let fields = &schema()["$defs"]["allowance"]["properties"];
        let create = &schema()["$defs"]["create"]["properties"];
        let token_schema =
            &create["assignment"]["allOf"][1]["properties"]["budget"]["properties"]["maxTokens"];
        let terms = Self {
            deadline: allowance["deadline"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)?,
            max_runs: bounded(&allowance["maxRuns"], &fields["maxRuns"])?,
            total_tokens: bounded(&allowance["maxTotalTokens"], &fields["maxTotalTokens"])?,
            per_run_tokens: bounded(&budget["maxTokens"], token_schema)?,
            per_run_seconds: bounded(&request["perRunSeconds"], &create["perRunSeconds"])?,
        };
        (budget["deadline"].as_f64() == Some(terms.deadline)
            && terms.per_run_tokens <= terms.total_tokens)
            .then_some(terms)
    }
}

/// The exact frozen rule for a responsibility. The project owns its action.
pub fn definition(view: &Value, project: &str) -> Value {
    let request = &view["request"];
    json!({
        "schemaVersion": 1,
        "id": view["automationId"],
        "name": request["name"],
        "enabled": true,
        "trigger": request["trigger"],
        "steps": [{
            "id": "responsibility",
            "action": "project.responsibility.run",
            "after": [],
            "arguments": {"projectPath": project, "responsibilityId": view["responsibilityId"]},
        }],
        "policy": {
            "maxRuntimeSeconds": request["perRunSeconds"],
            "maxModelTokens": request["assignment"]["budget"]["maxTokens"],
            "overlap": "serialize",
            "permissionMode": "auto",
            "maxStepAttempts": 1,
        },
    })
}

/// Durable effects use the frozen automation step identity as the occurrence
/// key. A replay of that key must return the same debit and child command.
pub fn child_command(identity: &str, occurrence: &str, digest: impl Fn(&[u8]) -> String) -> String {
    let key = json!([identity, occurrence]);
    format!(
        "responsibility-child:{}",
        digest(key.to_string().as_bytes())
    )
}

const INVALID_LEDGER: &str = "Invalid responsibility reservation evidence";

pub fn reservations<'a>(
    view: &'a Value,
    identity: &str,
    allowance: &Allowance,
    digest: impl Fn(&[u8]) -> String,
) -> Result<(&'a [Value], u64), &'static str> {
    let entries = view["occurrences"].as_array().ok_or(INVALID_LEDGER)?;
    let runs = entries.len() as u64;
    let tokens = allowance.per_run_tokens;
    let reserved = runs.checked_mul(tokens).ok_or(INVALID_LEDGER)?;
    if runs > allowance.max_runs
        || reserved > allowance.total_tokens
        || view["runsReserved"] != runs
        || view["tokensReserved"] != reserved
    {
        return Err(INVALID_LEDGER);
    }
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        let id = bounded_id(&entry["occurrenceId"]).ok_or(INVALID_LEDGER)?;
        if !seen.insert(id)
            || entry["reservedTokens"] != tokens
            || entry["commandId"] != child_command(identity, id, &digest)
            || !entry["deadline"]
                .as_f64()
                .is_some_and(|at| at > 0.0 && at <= allowance.deadline)
        {
            return Err(INVALID_LEDGER);
        }
    }
    Ok((entries, reserved))
}

#[derive(Debug, PartialEq)]
pub enum Reservation {
    Existing(Value),
    Inactive,
    Terminate(&'static str),
    New(Value),
}

pub fn plan_reservation(
    view: &Value,
    identity: &str,
    occurrence_id: &str,
    stopped: bool,
    now: f64,
    digest: impl Fn(&[u8]) -> String,
) -> Result<Reservation, &'static str> {
    if view["responsibilityId"] != identity
        || occurrence_id.trim().is_empty()
        || occurrence_id.chars().count() > 256
        || !now.is_finite()
        || now <= 0.0
    {
        return Err(INVALID_LEDGER);
    }
    let allowance = Allowance::from_request(&view["request"]).ok_or(INVALID_LEDGER)?;
    let (entries, reserved) = reservations(view, identity, &allowance, &digest)?;
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry["occurrenceId"] == occurrence_id)
    {
        return Ok(Reservation::Existing(entry.clone()));
    }
    match view["state"].as_str() {
        Some("active") => {}
        Some("publishing" | "paused" | "cancelled" | "expired" | "exhausted") => {
            return Ok(Reservation::Inactive);
        }
        _ => return Err(INVALID_LEDGER),
    }
    let tokens = allowance.per_run_tokens;
    if stopped {
        return Ok(Reservation::Terminate("cancelled"));
    }
    if now >= allowance.deadline {
        return Ok(Reservation::Terminate("expired"));
    }
    if entries.len() as u64 >= allowance.max_runs || tokens > allowance.total_tokens - reserved {
        return Ok(Reservation::Terminate("exhausted"));
    }
    let deadline = allowance
        .deadline
        .min(now + allowance.per_run_seconds as f64);
    Ok(Reservation::New(json!({
        "occurrenceId": occurrence_id,
        "commandId": child_command(identity, occurrence_id, digest),
        "reservedTokens": tokens,
        "deadline": deadline,
        "status": "reserved",
        "assignmentId": null,
    })))
}

fn bounded_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.chars().count() <= 256)
}

/// Match the dispatched action against its immutable automation snapshot. The
/// storage caller must also hold the run's current worker lease in its transaction.
pub struct Occurrence<'a> {
    pub project: &'a str,
    pub responsibility_id: &'a str,
    pub id: &'a str,
}

pub enum Allocation {
    Unchanged,
    Inactive(Value),
    Grant { record: Value, assignment: Value },
}

pub fn mark_inactive(record: &mut Value, index: usize, state: &str) -> Result<(), &'static str> {
    let view = &mut record["responsibilities"][index]["view"];
    let revision = view["revision"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        .ok_or(INVALID_LEDGER)?;
    view["revision"] = json!(revision);
    view["state"] = json!(state);
    Ok(())
}

pub fn assignment_head(head: Option<&Value>, owner: u64, project: &str) -> Option<(u64, Value)> {
    use crate::project_dispatch::{CUTOVER_FORMAT, STORAGE_FORMAT};
    let (version, mut state) = if let Some(head) = head {
        let envelope = &head["value"];
        if envelope["format"] != STORAGE_FORMAT
            || envelope["owner"] != owner
            || envelope["projectPath"] != project
        {
            return None;
        }
        (head["version"].as_u64()?, envelope["state"].clone())
    } else {
        (0, json!({}))
    };
    if !state.is_object() {
        return None;
    }
    if state.get("format").is_none() {
        state["format"] = json!(CUTOVER_FORMAT);
        state["phase"] = json!("ready");
        state["nextSequence"] = json!(0);
        state["counts"] = json!({"assignments":0,"batches":0,"coordinatorSettlements":0,"requestBudgets":0,"scopeChanges":0});
    }
    (state["format"] == CUTOVER_FORMAT && state["phase"] == "ready").then_some((version, state))
}

pub fn scope_change_count(head: &Value) -> Option<usize> {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    let maximum = SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_scope_change_v1.schema.json"
        ))
        .expect("project scope change schema")
    })["limits"]["changesPerProject"]
        .as_u64()?;
    let count = head["counts"]["scopeChanges"].as_u64()?;
    (count <= maximum).then_some(count as usize)
}

pub fn matches_binding(row: &Value, binding: &Value, owner: u64, project: &str) -> bool {
    let version = &row["bindingRevision"];
    let value = &binding["value"];
    version.as_u64().is_some_and(|version| version > 0)
        && &binding["version"] == version
        && value
            .get("revision")
            .is_none_or(|revision| revision == version)
        && value["user_id"] == owner
        && value["projectPath"] == project
        && value["conversationId"] == row["view"]["request"]["assignment"]["coordinatorId"]
        && value
            .get("availability")
            .is_none_or(|availability| availability == "available")
}

impl<'a> Occurrence<'a> {
    pub fn dispatch(
        run: &'a Value,
        owner: u64,
        tenant: &str,
    ) -> Result<Option<Self>, &'static str> {
        if run["actions"].get("project.responsibility.run").is_none()
            || run["steps"]["responsibility"]["status"] != "dispatching"
        {
            return Ok(None);
        }
        if !run["cancelCommand"].is_null() {
            return Err("Cancelled automation cannot reserve a responsibility occurrence");
        }
        Self::effect(run, owner, tenant).map(Some)
    }

    pub fn effect(run: &'a Value, owner: u64, tenant: &str) -> Result<Self, &'static str> {
        let denied = "Responsibility automation grant differs from its frozen action";
        let step = &run["steps"]["responsibility"];
        let project = step["arguments"]["projectPath"]
            .as_str()
            .filter(|path| path.starts_with('/') && path.chars().count() <= 4096)
            .ok_or(denied)?;
        let identity = bounded_id(&step["arguments"]["responsibilityId"]).ok_or(denied)?;
        let run_id = bounded_id(&run["id"]).ok_or(denied)?;
        let effect = bounded_id(&step["effectKey"]).ok_or(denied)?;
        let expected_subject = format!("automation:{owner}:{identity}");
        let principal = &run["principal"];
        if run["ownerId"] != owner
            || run["tenantId"].as_str().unwrap_or_default() != tenant
            || run["definitionId"] != identity
            || principal["kind"] != "system"
            || principal["owner_user_id"] != owner
            || principal["tenant_id"].as_str().unwrap_or_default() != tenant
            || principal["subject_id"] != expected_subject
            || effect != format!("{run_id}:responsibility")
            || step["attempts"] != 1
        {
            return Err(denied);
        }
        Ok(Self {
            project,
            responsibility_id: identity,
            id: effect,
        })
    }

    pub fn record_index(
        &self,
        record: &Value,
        run: &Value,
        owner: u64,
        tenant: &str,
    ) -> Option<usize> {
        let tenant = json!((!tenant.is_empty()).then_some(tenant));
        if record["owner"] != owner || record["projectPath"] != self.project {
            return None;
        }
        let rows = record["responsibilities"].as_array()?;
        rows.iter().position(|row| {
            let view = &row["view"];
            view["responsibilityId"] == self.responsibility_id
                && view["automationId"] == self.responsibility_id
                && view["projectPath"] == self.project
                && view["owner"] == owner
                && view["tenant"] == tenant
                && row["principal"]["kind"] == "user"
                && row["principal"]["owner_user_id"] == owner
                && row["principal"]["tenant_id"] == tenant
                && definition(view, self.project) == run["snapshot"]
        })
    }

    /// The caller checks the exact binding, participants, human Turn and Stop
    /// records before applying this plan under the live automation worker lease.
    pub fn allocate(
        &self,
        mut record: Value,
        index: usize,
        stopped: bool,
        now: f64,
        run_deadline: f64,
        digest: impl Fn(&[u8]) -> String,
    ) -> Result<Allocation, &'static str> {
        let row = &mut record["responsibilities"][index];
        let subject = row["principal"]["subject_id"].clone();
        let created = row["createdAt"].clone();
        let binding_revision = row["bindingRevision"].clone();
        let view = &mut row["view"];
        let plan = plan_reservation(view, self.responsibility_id, self.id, stopped, now, &digest)?;
        let revision = || {
            view["revision"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .ok_or(INVALID_LEDGER)
        };
        let mut entry = match plan {
            Reservation::Existing(_) | Reservation::Inactive => return Ok(Allocation::Unchanged),
            Reservation::Terminate(state) => {
                mark_inactive(&mut record, index, state)?;
                return Ok(Allocation::Inactive(record));
            }
            Reservation::New(entry) => entry,
        };
        if !run_deadline.is_finite() || now >= run_deadline {
            return Ok(Allocation::Unchanged);
        }
        let deadline = entry["deadline"]
            .as_f64()
            .ok_or(INVALID_LEDGER)?
            .min(run_deadline);
        let command = entry["commandId"].as_str().ok_or(INVALID_LEDGER)?;
        let assignment_id = format!("pra_{}", digest(command.as_bytes()));
        let tokens = entry["reservedTokens"].as_u64().ok_or(INVALID_LEDGER)?;
        entry["deadline"] = json!(deadline);
        entry["status"] = json!("active");
        entry["assignmentId"] = json!(assignment_id);
        let mut request = view["request"]["assignment"].clone();
        request["budget"]["deadline"] = json!(deadline);
        let assignment = json!({
            "id":assignment_id,"request":request,"execution":null,"review":null,"modelAttempts":[],
            "grant":{
                "owner":view["owner"],"tenant":view["tenant"],"subject":subject,
                "revision":1,"lifecycleVersion":1,"revoked":false,"createdAt":created,
                "bindingRevision":binding_revision,
                "responsibility":{"id":self.responsibility_id,"occurrence":self.id},
            },
        });
        let used = view["tokensReserved"]
            .as_u64()
            .and_then(|reserved| reserved.checked_add(tokens))
            .ok_or(INVALID_LEDGER)?;
        view["revision"] = json!(revision()?);
        view["tokensReserved"] = json!(used);
        let entries = view["occurrences"].as_array_mut().ok_or(INVALID_LEDGER)?;
        entries.push(entry);
        view["runsReserved"] = json!(entries.len());
        let max_bytes = schema()["limits"]["maxRecordBytes"]
            .as_u64()
            .expect("responsibility bytes limit");
        if serde_json::to_vec(&record)
            .map_err(|_| INVALID_LEDGER)?
            .len() as u64
            > max_bytes
        {
            return Err("Responsibility record exceeds its byte bound");
        }
        Ok(Allocation::Grant { record, assignment })
    }
}

/// Running project workers recheck the standing authority at the same point
/// as the ordinary project grant. A paused rule may finish its accepted work.
pub fn child_admitted(record: &Value, assignment: &Value, now: f64) -> bool {
    let grant = &assignment["grant"];
    let request = &assignment["request"];
    let marker = &grant["responsibility"];
    let (Some(identity), Some(occurrence)) =
        (bounded_id(&marker["id"]), bounded_id(&marker["occurrence"]))
    else {
        return false;
    };
    if record["owner"] != grant["owner"] || record["projectPath"] != request["projectPath"] {
        return false;
    }
    let Some(rows) = record["responsibilities"].as_array() else {
        return false;
    };
    rows.iter().any(|row| {
        let view = &row["view"];
        let mut frozen = view["request"]["assignment"].clone();
        if !frozen["budget"].is_object() {
            return false;
        }
        frozen["budget"]["deadline"] = request["budget"]["deadline"].clone();
        view["responsibilityId"] == identity
            && view["tenant"] == grant["tenant"]
            && view["owner"] == grant["owner"]
            && view["projectPath"] == request["projectPath"]
            && &frozen == request
            && matches!(
                view["state"].as_str(),
                Some("active" | "paused" | "exhausted")
            )
            && view["occurrences"].as_array().is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["occurrenceId"] == occurrence
                        && entry["assignmentId"] == assignment["id"]
                        && entry["deadline"]
                            .as_f64()
                            .is_some_and(|deadline| deadline > now)
                        && entry["deadline"] == request["budget"]["deadline"]
                        && entry["reservedTokens"] == request["budget"]["maxTokens"]
                        && entry["status"] == "active"
                })
            })
    })
}

pub fn child_settlement(child: &Value, execution: &Value, cancelling: bool) -> &'static str {
    let Some(status) = execution["status"].as_str() else {
        return "unknown";
    };
    if status == "unknown" {
        return "unknown";
    }
    if !matches!(status, "completed" | "failed" | "cancelled" | "aborted") {
        return if cancelling { "unknown" } else { "active" };
    }
    let attempts = child["modelAttempts"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let tools = child["toolAttempts"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let uncertain = attempts.iter().any(|attempt| {
        attempt["phase"] == "dispatch_intent"
            || (attempt["phase"] == "settled" && attempt["usage_complete"] != true)
    }) || tools.iter().any(|attempt| {
        !matches!(
            attempt["phase"].as_str(),
            Some("not_entered" | "executor_returned")
        )
    });
    if uncertain || (attempts.is_empty() && status == "completed") {
        return "unknown";
    }
    if cancelling || matches!(status, "cancelled" | "aborted") {
        return "cancelled";
    }
    if status == "completed" {
        "completed"
    } else {
        "failed"
    }
}

pub struct Settlement<'a> {
    pub occurrence: Occurrence<'a>,
    pub status: &'static str,
}

impl<'a> Settlement<'a> {
    pub fn transition(
        current: &Value,
        run: &'a Value,
        owner: u64,
        tenant: &str,
    ) -> Result<Option<Self>, &'static str> {
        if run["actions"].get("project.responsibility.run").is_none() {
            return Ok(None);
        }
        let step = &run["steps"]["responsibility"];
        let prior = &current["steps"]["responsibility"];
        if !matches!(
            prior["status"].as_str(),
            Some("dispatching" | "waiting_agent" | "reconciliation_required")
        ) {
            return Ok(None);
        }
        let status = match step["status"].as_str() {
            Some("succeeded" | "failed") => match step["output"]["status"].as_str() {
                Some("succeeded") => "completed",
                Some("failed") => "failed",
                Some("cancelled") => "cancelled",
                _ => return Err("Responsibility terminal effect has no settlement receipt"),
            },
            Some("reconciliation_required")
                if step["error"]["code"] == "responsibility_effect_unconfirmed"
                    && step["error"] != prior["error"] =>
            {
                "unknown"
            }
            _ => return Ok(None),
        };
        let occurrence = Occurrence::effect(run, owner, tenant)?;
        if status != "unknown"
            && (step["output"]["responsibilityId"] != occurrence.responsibility_id
                || step["output"]["occurrenceId"] != occurrence.id)
        {
            return Err("Responsibility settlement identity differs");
        }
        Ok(Some(Self { occurrence, status }))
    }

    pub fn confirms(&self, child: &Value, attempt: &Value) -> bool {
        if child["execution"].is_null() {
            return self.status == "cancelled" && child["grant"]["revoked"] == true;
        }
        attempt["attemptId"] == child["execution"]["attemptId"]
            && attempt["turnId"] == child["execution"]["turnId"]
            && attempt["conversationId"] == child["request"]["recipientId"]
            && child_settlement(child, attempt, child["grant"]["revoked"] == true) == self.status
    }

    pub fn write(&self, view: &mut Value) -> Result<bool, &'static str> {
        let occurrences = view["occurrences"].as_array_mut().ok_or(INVALID_LEDGER)?;
        let Some(entry) = occurrences
            .iter_mut()
            .find(|entry| entry["occurrenceId"] == self.occurrence.id)
        else {
            return if matches!(self.status, "cancelled" | "unknown") {
                Ok(false)
            } else {
                Err(INVALID_LEDGER)
            };
        };
        if entry["status"] == self.status {
            return Ok(false);
        }
        if matches!(
            entry["status"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            return Err("Responsibility occurrence already settled");
        }
        entry["status"] = json!(self.status);
        let revision = view["revision"]
            .as_u64()
            .and_then(|n| n.checked_add(1))
            .ok_or(INVALID_LEDGER)?;
        view["revision"] = json!(revision);
        Ok(true)
    }
}

/// Only Stop for the original coordination scope affects a standing grant.
pub fn stopped_by(row: &Value, change: &Value) -> bool {
    change["request"]["kind"] == "stop_project"
        && change["request"]["coordinatorId"]
            == row["view"]["request"]["assignment"]["coordinatorId"]
        && change["tenant"] == row["view"]["tenant"]
        && change["createdAt"]
            .as_f64()
            .zip(row["createdAt"].as_f64())
            .is_some_and(|(stop, created)| stop >= created)
}

pub fn scope_is_stopped(row: &Value, documents: &Value, count: usize) -> Option<bool> {
    let docs = documents.as_array().filter(|docs| docs.len() == count)?;
    let mut stopped = false;
    for document in docs {
        let change = &document["value"]["record"];
        if change["owner"] != row["view"]["owner"]
            || change["request"]["projectPath"] != row["view"]["projectPath"]
        {
            return None;
        }
        stopped |= stopped_by(row, change);
    }
    Some(stopped)
}

/// A companion mutation within the definition publication transaction.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub project_path: String,
    pub expected_version: u64,
    pub binding_revision: u64,
    pub command_id: String,
    pub principal: Value,
    pub request: Value,
}

/// Make the responsibility and its disabled automation rule visible together.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    pub project_path: String,
    pub expected_version: u64,
    pub expected_revision: u64,
    pub target: String,
}

impl Control {
    pub fn valid(&self) -> bool {
        self.project_path.starts_with('/')
            && self.project_path.chars().count() <= 4096
            && self.expected_version > 0
            && self.expected_revision > 0
            && matches!(self.target.as_str(), "paused" | "cancelled" | "disabled")
    }

    pub fn apply(
        &self,
        envelope: &Value,
        rule: &Value,
        owner: u64,
        tenant: &str,
    ) -> Result<Option<Value>, &'static str> {
        if !rule.is_object() {
            return Err("Malformed responsibility automation rule");
        }
        let mut record = envelope["value"].clone();
        let mut expected = rule.clone();
        expected["enabled"] = json!(true);
        if envelope["version"] != self.expected_version
            || record["owner"] != owner
            || record["projectPath"] != self.project_path
        {
            return Err("Responsibility project or revision changed");
        }
        let rows = record["responsibilities"]
            .as_array_mut()
            .ok_or("Malformed project responsibility record")?;
        let index = rows
            .iter()
            .position(|row| {
                let view = &row["view"];
                view["owner"] == owner
                    && view["tenant"] == json!((!tenant.is_empty()).then_some(tenant))
                    && view["projectPath"] == self.project_path
                    && view["responsibilityId"] == expected["id"]
                    && definition(view, &self.project_path) == expected
            })
            .ok_or("Responsibility differs from its frozen automation rule")?;
        let view = &rows[index]["view"];
        if view["revision"] != self.expected_revision {
            return Err("Responsibility revision changed");
        }
        let current = view["state"]
            .as_str()
            .ok_or("Malformed responsibility state")?;
        if self.target == "disabled" {
            return if matches!(current, "paused" | "cancelled" | "expired" | "exhausted") {
                Ok(None)
            } else {
                Err("Active responsibility cannot be disabled without a state change")
            };
        }
        if current == self.target {
            return Ok(None);
        }
        if current == "publishing" || (self.target == "paused" && current != "active") {
            return Err("Responsibility does not allow this state transition");
        }
        mark_inactive(&mut record, index, &self.target)?;
        Ok(Some(record))
    }
}

impl Publication {
    pub fn binding_matches(&self, binding: &Value, owner: u64) -> bool {
        let value = &binding["value"];
        binding["version"] == self.binding_revision
            && value
                .get("revision")
                .is_none_or(|revision| revision == self.binding_revision)
            && value["user_id"] == owner
            && value["projectPath"] == self.project_path
            && value["conversationId"] == self.request["assignment"]["coordinatorId"]
            && value
                .get("availability")
                .is_none_or(|availability| availability == "available")
    }

    pub fn created_at(&self, current: Option<&Value>, row: &Value) -> Option<f64> {
        current
            .and_then(|stored| stored["value"]["responsibilities"].as_array())
            .and_then(|rows| {
                rows.iter().find(|prior| {
                    prior["view"]["responsibilityId"] == row["view"]["responsibilityId"]
                })
            })
            .unwrap_or(row)["createdAt"]
            .as_f64()
            .filter(|created| created.is_finite() && *created > 0.0)
    }

    /// Create the row from the trusted publication scope and clock. The digest
    /// implementation comes from the selected storage authority.
    pub fn row(
        &self,
        owner: u64,
        tenant: &str,
        approved_by: &str,
        now_ms: u64,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> Option<Value> {
        let tenant = (!tenant.is_empty()).then_some(tenant);
        let assignment = &self.request["assignment"];
        let allowance = Allowance::from_request(&self.request)?;
        let created_at = now_ms as f64 / 1000.0;
        let text = |value: &str, limit| {
            !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= limit
        };
        let id_text = |value: &Value| value.as_str().is_some_and(|id| text(id, 256));
        if owner == 0
            || !text(&self.project_path, 4096)
            || !text(&self.command_id, 256)
            || !self.project_path.starts_with('/')
            || (self.project_path != "/"
                && self.project_path[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | "..")))
            || self.binding_revision == 0
            || self.principal["kind"] != "user"
            || self.principal["owner_user_id"] != owner
            || self.principal["tenant_id"] != json!(tenant)
            || self.principal["subject_id"] != approved_by
            || self.expected_version > 9_007_199_254_740_991
            || now_ms == 0
            || allowance.deadline <= created_at
            || self.request["projectPath"] != self.project_path
            || assignment["projectPath"] != self.project_path
            || !id_text(&assignment["coordinatorId"])
            || !id_text(&assignment["recipientId"])
            || !id_text(&assignment["model"])
            || !assignment["brief"]
                .as_str()
                .is_some_and(|brief| text(brief, 65_536))
            || assignment["coordinatorId"] == assignment["recipientId"]
            || assignment["authorizationSource"]["conversationId"] != assignment["coordinatorId"]
            || !assignment["authorizationSource"]
                .as_object()
                .is_some_and(|source| source.len() == 3)
            || !id_text(&assignment["authorizationSource"]["turnId"])
            || !assignment["authorizationSource"]["projectionRevision"]
                .as_u64()
                .is_some_and(|revision| revision > 0)
            || assignment["budget"]["maxModelRequests"] != 1
            || !assignment["profile"].is_object()
            || !crate::project_dispatch::tool_free_consultation_profile(&assignment["profile"])
            || ["dependencies", "attachments", "acceptance"]
                .iter()
                .any(|field| {
                    assignment
                        .get(field)
                        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
                })
            || [
                "delegation",
                "delegationInputHash",
                "coordinatorWake",
                "reworkOf",
            ]
            .iter()
            .any(|field| assignment.get(field).is_some())
        {
            return None;
        }
        let identity = json!([owner, tenant, self.project_path, self.command_id]);
        let id = format!("pr_{}", digest(identity.to_string().as_bytes()));
        Some(json!({
            "view": {"responsibilityId":id,"revision":2,"owner":owner,"tenant":tenant,
                "projectPath":self.project_path,"request":self.request,"state":"active",
                "automationId":id,"runsReserved":0,"tokensReserved":0,"occurrences":[]},
            "principal":self.principal,"commandId":self.command_id,"createdAt":created_at,
            "bindingRevision":self.binding_revision,
        }))
    }

    /// Append a new active row or recover its earlier publishing intent.
    /// An exact replay returns no replacement document.
    pub fn append(
        &self,
        current: Option<&Value>,
        row: Value,
        owner: u64,
    ) -> Result<Option<Value>, &'static str> {
        let mut record = match current {
            Some(stored) => stored["value"].clone(),
            None => json!({"owner":owner,"projectPath":self.project_path,"responsibilities":[]}),
        };
        if record["owner"] != owner || record["projectPath"] != self.project_path {
            return Err("Responsibility record binding changed");
        }
        let rows = record["responsibilities"]
            .as_array_mut()
            .ok_or("Responsibility record is malformed")?;
        let id = &row["view"]["responsibilityId"];
        let existing = rows
            .iter()
            .position(|prior| &prior["view"]["responsibilityId"] == id);
        if let Some(index) = existing {
            let prior = &rows[index];
            if prior["commandId"] != row["commandId"]
                || prior["principal"] != row["principal"]
                || prior["view"]["request"] != row["view"]["request"]
                || prior["view"]["tenant"] != row["view"]["tenant"]
            {
                return Err("Responsibility publication evidence changed");
            }
            if prior["view"]["state"] != "publishing" {
                return Ok(None);
            }
        }
        let version = current.map_or(Some(0), |stored| stored["version"].as_u64());
        if version != Some(self.expected_version) {
            return Err("Responsibility version changed");
        }
        let limits = &schema()["limits"];
        let (max_rows, max_bytes) = (
            limits["responsibilitiesPerProject"]
                .as_u64()
                .expect("responsibility count limit"),
            limits["maxRecordBytes"]
                .as_u64()
                .expect("responsibility bytes limit"),
        );
        if let Some(index) = existing {
            let prior = &mut rows[index];
            if prior["bindingRevision"] != row["bindingRevision"]
                || prior["view"]["revision"] != 1
                || prior["view"]["occurrences"] != json!([])
            {
                return Err("Responsibility publishing intent changed");
            }
            prior["view"] = row["view"].clone();
        } else {
            if rows.len() as u64 >= max_rows {
                return Err("Responsibility capacity reached");
            }
            rows.push(row);
        }
        if serde_json::to_vec(&record)
            .map_err(|_| "Invalid responsibility record")?
            .len() as u64
            > max_bytes
        {
            return Err("Responsibility record exceeds its byte bound");
        }
        Ok(Some(record))
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::*;

    fn test_digest(bytes: &[u8]) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        format!("{:016x}{:016x}", h.finish(), bytes.len())
    }

    fn valid_request(project: &str, deadline: f64) -> Value {
        json!({
            "name": "Nightly audit",
            "projectPath": project,
            "trigger": {"kind": "interval", "seconds": 3600},
            "perRunSeconds": 120,
            "allowance": {
                "deadline": deadline,
                "maxRuns": 2,
                "maxTotalTokens": 2000,
            },
            "assignment": {
                "projectPath": project,
                "coordinatorId": "coordinator-1",
                "recipientId": "worker-1",
                "model": "gpt-5",
                "brief": "Audit the repo cleanly",
                "authorizationSource": {
                    "conversationId": "coordinator-1",
                    "turnId": "turn-1",
                    "projectionRevision": 3,
                },
                "budget": {
                    "deadline": deadline,
                    "maxTokens": 1000,
                    "maxModelRequests": 1,
                },
                "profile": {
                    "mode": "consult",
                    "tools": [],
                    "readPaths": [],
                    "writePaths": [],
                }
            }
        })
    }

    fn valid_publication(project: &str, deadline: f64) -> Publication {
        Publication {
            project_path: project.into(),
            expected_version: 0,
            binding_revision: 4,
            command_id: "cmd-pub-1".into(),
            principal: json!({
                "kind": "user",
                "owner_user_id": 7,
                "tenant_id": null,
                "subject_id": "user-7",
            }),
            request: valid_request(project, deadline),
        }
    }

    #[test]
    fn allowance_publication_row_and_append_enforce_bounds_and_idempotency() {
        let pub_req = valid_publication("/repo", 2_000_000.0);
        let allowance = Allowance::from_request(&pub_req.request).expect("valid allowance");
        assert_eq!(allowance.max_runs, 2);
        assert_eq!(allowance.total_tokens, 2000);
        assert_eq!(allowance.per_run_tokens, 1000);

        // Mismatched assignment budget deadline or per_run > total rejected.
        let mut bad_req = pub_req.request.clone();
        bad_req["assignment"]["budget"]["deadline"] = json!(1_999_999.0);
        assert!(Allowance::from_request(&bad_req).is_none());
        bad_req = pub_req.request.clone();
        bad_req["allowance"]["maxTotalTokens"] = json!(500);
        assert!(Allowance::from_request(&bad_req).is_none());

        // Row creation validates scope, path normalization, binding, and profile.
        let row = pub_req
            .row(7, "", "user-7", 1_000_000_000, test_digest)
            .expect("valid publication row");
        assert_eq!(row["view"]["state"], "active");
        assert_eq!(row["view"]["revision"], 2);
        assert!(pub_req
            .row(8, "", "user-7", 1_000_000_000, test_digest)
            .is_none());
        assert!(pub_req
            .row(7, "", "wrong-user", 1_000_000_000, test_digest)
            .is_none());
        assert!(pub_req
            .row(7, "", "user-7", 2_500_000_000, test_digest)
            .is_none());

        // Binding check matches version, owner, path, coordinator, and availability.
        let binding = json!({
            "version": 4,
            "value": {
                "revision": 4,
                "user_id": 7,
                "projectPath": "/repo",
                "conversationId": "coordinator-1",
                "availability": "available",
            }
        });
        assert!(pub_req.binding_matches(&binding, 7));
        assert!(matches_binding(&row, &binding, 7, "/repo"));
        assert!(!pub_req.binding_matches(&binding, 8));

        // Append inserts fresh row, replay returns Ok(None), tampered replay errors.
        let record = pub_req
            .append(None, row.clone(), 7)
            .expect("append succeeds")
            .expect("new record returned");
        let stored = json!({"version": 1, "value": record});
        assert_eq!(
            pub_req
                .append(Some(&stored), row.clone(), 7)
                .expect("exact replay is no-op"),
            None
        );

        let mut tampered = row.clone();
        tampered["commandId"] = json!("cmd-other");
        assert_eq!(
            pub_req.append(Some(&stored), tampered, 7).unwrap_err(),
            "Responsibility publication evidence changed"
        );

        // Recovering an earlier publishing intent promotes it from revision 1 to active.
        let mut publishing_record = stored.clone();
        publishing_record["version"] = json!(0);
        publishing_record["value"]["responsibilities"][0]["view"]["state"] = json!("publishing");
        publishing_record["value"]["responsibilities"][0]["view"]["revision"] = json!(1);
        let promoted = pub_req
            .append(Some(&publishing_record), row, 7)
            .expect("recover publishing intent")
            .expect("promoted record returned");
        assert_eq!(promoted["responsibilities"][0]["view"]["state"], "active");
        assert_eq!(promoted["responsibilities"][0]["view"]["revision"], 2);
    }

    #[test]
    fn occurrence_dispatch_allocation_admission_and_settlement_lifecycle() {
        let pub_req = valid_publication("/repo", 2_000_000.0);
        let row = pub_req
            .row(7, "", "user-7", 1_000_000_000, test_digest)
            .unwrap();
        let id = row["view"]["responsibilityId"].as_str().unwrap().to_owned();
        let rule = definition(&row["view"], "/repo");
        let record = pub_req.append(None, row.clone(), 7).unwrap().unwrap();

        let run = json!({
            "id": "run-1",
            "ownerId": 7,
            "tenantId": null,
            "definitionId": id,
            "cancelCommand": null,
            "principal": {
                "kind": "system",
                "owner_user_id": 7,
                "tenant_id": null,
                "subject_id": format!("automation:7:{id}"),
            },
            "actions": {"project.responsibility.run": {}},
            "snapshot": rule,
            "steps": {
                "responsibility": {
                    "status": "dispatching",
                    "attempts": 1,
                    "effectKey": "run-1:responsibility",
                    "arguments": {
                        "projectPath": "/repo",
                        "responsibilityId": id,
                    }
                }
            }
        });

        let occ = Occurrence::dispatch(&run, 7, "")
            .expect("dispatch ok")
            .expect("matching occurrence");
        assert_eq!(occ.id, "run-1:responsibility");

        // Cancelled run is refused.
        let mut cancelled_run = run.clone();
        cancelled_run["cancelCommand"] = json!("stop-1");
        assert_eq!(
            Occurrence::dispatch(&cancelled_run, 7, "").err(),
            Some("Cancelled automation cannot reserve a responsibility occurrence")
        );

        let idx = occ
            .record_index(&record, &run, 7, "")
            .expect("finds matching responsibility row");
        assert_eq!(idx, 0);

        // Allocate grants first occurrence and updates reserved counters.
        let Allocation::Grant {
            record: after_first,
            assignment,
        } = occ
            .allocate(
                record.clone(),
                idx,
                false,
                1_500_000.0,
                1_500_500.0,
                test_digest,
            )
            .expect("allocate succeeds")
        else {
            panic!("expected Allocation::Grant");
        };
        assert_eq!(
            after_first["responsibilities"][0]["view"]["runsReserved"],
            1
        );
        assert_eq!(
            after_first["responsibilities"][0]["view"]["tokensReserved"],
            1000
        );
        assert!(child_admitted(&after_first, &assignment, 1_500_010.0));
        assert!(
            !child_admitted(&after_first, &assignment, 1_500_200.0),
            "expired deadline denies admission"
        );

        // Replaying the same occurrence returns Unchanged.
        assert!(matches!(
            occ.allocate(
                after_first.clone(),
                idx,
                false,
                1_500_005.0,
                1_500_500.0,
                test_digest
            )
            .unwrap(),
            Allocation::Unchanged
        ));

        // Stopped scope terminates with cancelled state.
        let occ2 = Occurrence {
            project: "/repo",
            responsibility_id: &id,
            id: "run-2:responsibility",
        };
        let Allocation::Inactive(stopped_rec) = occ2
            .allocate(
                after_first.clone(),
                idx,
                true,
                1_500_010.0,
                1_500_500.0,
                test_digest,
            )
            .unwrap()
        else {
            panic!("expected Inactive on stopped scope");
        };
        assert_eq!(
            stopped_rec["responsibilities"][0]["view"]["state"],
            "cancelled"
        );

        // Expired clock terminates with expired state.
        let Allocation::Inactive(expired_rec) = occ2
            .allocate(
                after_first.clone(),
                idx,
                false,
                2_000_001.0,
                2_500_000.0,
                test_digest,
            )
            .unwrap()
        else {
            panic!("expected Inactive on expired deadline");
        };
        assert_eq!(
            expired_rec["responsibilities"][0]["view"]["state"],
            "expired"
        );

        // Settlement transition, confirmation, and idempotent write.
        let mut settled_run = run.clone();
        settled_run["steps"]["responsibility"]["status"] = json!("succeeded");
        settled_run["steps"]["responsibility"]["output"] = json!({
            "status": "succeeded",
            "responsibilityId": id,
            "occurrenceId": "run-1:responsibility",
        });
        let settlement = Settlement::transition(&run, &settled_run, 7, "")
            .expect("settlement ok")
            .expect("settlement produced");
        assert_eq!(settlement.status, "completed");

        let child = json!({
            "request": {"recipientId": "worker-1"},
            "execution": {"attemptId": "att-1", "turnId": "turn-1"},
            "grant": {"revoked": false},
            "modelAttempts": [{"phase": "settled", "usage_complete": true}],
            "toolAttempts": [{"phase": "executor_returned"}],
        });
        let attempt = json!({
            "attemptId": "att-1",
            "turnId": "turn-1",
            "conversationId": "worker-1",
            "status": "completed",
        });
        assert!(settlement.confirms(&child, &attempt));
        assert_eq!(child_settlement(&child, &attempt, false), "completed");
        assert_eq!(child_settlement(&child, &attempt, true), "cancelled");

        let mut view = after_first["responsibilities"][0]["view"].clone();
        assert!(settlement
            .write(&mut view)
            .expect("first settlement writes"));
        assert!(
            !settlement
                .write(&mut view)
                .expect("duplicate settlement is idempotent"),
            "second identical write returns false"
        );
        let failed_settlement = Settlement {
            occurrence: occ,
            status: "failed",
        };
        assert_eq!(
            failed_settlement.write(&mut view).unwrap_err(),
            "Responsibility occurrence already settled"
        );
    }

    #[test]
    fn control_stop_detection_and_assignment_head_enforce_invariants() {
        let pub_req = valid_publication("/repo", 2_000_000.0);
        let row = pub_req
            .row(7, "", "user-7", 1_000_000_000, test_digest)
            .unwrap();
        let rule = definition(&row["view"], "/repo");
        let record = pub_req.append(None, row.clone(), 7).unwrap().unwrap();
        let envelope = json!({"version": 1, "value": record});

        let pause = Control {
            project_path: "/repo".into(),
            expected_version: 1,
            expected_revision: 2,
            target: "paused".into(),
        };
        assert!(pause.valid());
        let paused = pause
            .apply(&envelope, &rule, 7, "")
            .expect("pause ok")
            .expect("pause updates record");
        assert_eq!(paused["responsibilities"][0]["view"]["state"], "paused");
        assert_eq!(paused["responsibilities"][0]["view"]["revision"], 3);

        // Disabling an active responsibility directly is rejected, but disabling a paused one succeeds as None.
        let disable_active = Control {
            project_path: "/repo".into(),
            expected_version: 1,
            expected_revision: 2,
            target: "disabled".into(),
        };
        assert_eq!(
            disable_active.apply(&envelope, &rule, 7, "").unwrap_err(),
            "Active responsibility cannot be disabled without a state change"
        );
        let disable_paused = Control {
            project_path: "/repo".into(),
            expected_version: 2,
            expected_revision: 3,
            target: "disabled".into(),
        };
        assert_eq!(
            disable_paused
                .apply(&json!({"version": 2, "value": paused}), &rule, 7, "")
                .unwrap(),
            None
        );

        // Stop scope matching.
        let stop_doc = json!({
            "value": {
                "record": {
                    "owner": 7,
                    "tenant": null,
                    "createdAt": 1_000_001.0,
                    "request": {
                        "kind": "stop_project",
                        "projectPath": "/repo",
                        "coordinatorId": "coordinator-1",
                    }
                }
            }
        });
        assert_eq!(scope_is_stopped(&row, &json!([stop_doc]), 1), Some(true));
        assert_eq!(scope_is_stopped(&row, &json!([]), 0), Some(false));
        assert_eq!(scope_is_stopped(&row, &json!([]), 1), None);

        // Fresh assignment_head initializes ready cutover state and scope_change_count reads bounds.
        let (ver, head) = assignment_head(None, 7, "/repo").expect("fresh head");
        assert_eq!(ver, 0);
        assert_eq!(head["phase"], "ready");
        assert_eq!(scope_change_count(&head), Some(0));
    }
}
