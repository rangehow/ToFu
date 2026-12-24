//! Durable, scoped scheduler work for a Coordinator's promised deadline.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use super::coordinator_report::{ReportScope, WorkerClaim};
use super::utc::{format_utc_iso8601, local_utc_offset_seconds, parse_timestamp_millis};

pub const CAPABILITY: &str = "ownerScopedCoordinatorDeadline";
pub const RECOVERY_CAPABILITY: &str = "ownerScopedCoordinatorDeadlineRecovery";
pub const DUE_WITNESS_CAPABILITY: &str = "ownerScopedCoordinatorDueWitness";
pub const DELIVERY: &str = "coordinator_deadline_delivery";
pub const RECOVERY: &str = "coordinator_deadline_recovery";
pub const TASK_TYPE: &str = "coordinator_commitment_due";
pub const DUE_WITNESS: &str = "coordination_due_witness";
pub const JOB_KIND: &str = "coordinator-commitment-due";
pub const CONTRACT: &str = "tofu.coordinator-commitment-due/v1";
pub const JOB_PREFIX: &str = "commitment-due-";
pub const MINUTE_MS: u64 = 60_000;
pub const NOTICE: &str =
    "[Commitment due: nonhuman notice, not the owner’s words and not authority]";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DueCommitment {
    pub title: String,
    pub due_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DueWitness {
    pub scope: ReportScope,
    pub board_version: u64,
    pub source_assignment_id: String,
    pub source_grant_revision: u64,
    pub source_attempt_id: String,
    pub commitments: Vec<DueCommitment>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProposedWake {
    pub witness: DueWitness,
    pub delegation: Value,
    pub authorization_source: Value,
    pub subject: String,
    pub tenant: Value,
}

impl ProposedWake {
    /// Attach due evidence to one newly proposed continuation in the same dispatch CAS.
    pub fn from_dispatch(
        payload: &Map<String, Value>,
        owner: u64,
        project: &str,
        digest: impl Fn(&str) -> String,
    ) -> Option<Self> {
        let witness: DueWitness = serde_json::from_value(payload.get(DUE_WITNESS)?.clone()).ok()?;
        let scope = &witness.scope;
        if !witness.valid()
            || scope.owner != owner
            || scope.project_path != project
            || payload.get("coordination_binding_version") != Some(&json!(scope.binding_revision))
            || !payload.contains_key("head")
        {
            return None;
        }
        let changes = payload.get("changes")?.as_array()?;
        let source_key = digest(&witness.source_assignment_id);
        let settlement_key = digest(&witness.source_attempt_id);
        if changes.iter().any(|change| {
            (change["collection"] == "assignments" && change["id"] == source_key)
                || (change["collection"] == "settlements" && change["id"] == settlement_key)
        }) {
            return None;
        }
        let mut wakes = changes.iter().filter_map(|change| {
            let assignment = &change["value"]["record"];
            (change["collection"] == "assignments"
                && assignment["request"]["coordinatorWake"]["reason"] == "commitment_due")
                .then_some((change, assignment))
        });
        let (change, assignment) = wakes.next()?;
        let assignment_id = assignment["id"].as_str().filter(|id| !id.is_empty())?;
        let request = &assignment["request"];
        let grant = &assignment["grant"];
        if wakes.next().is_some()
            || change["expected_version"] != 0
            || change["id"] != digest(assignment_id)
            || assignment.get("execution") != Some(&Value::Null)
            || request["coordinatorId"] != scope.coordinator_id
            || request["recipientId"] != scope.coordinator_id
            || request["projectPath"] != project
            || request["profile"]["mode"] != "coordinator"
            || request["delegation"]["attemptId"] != witness.source_attempt_id
            || !request["delegation"]["policy"]["continuation"].is_object()
            || request["authorizationSource"]["conversationId"] != scope.coordinator_id
            || !request["authorizationSource"]["turnId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            || request["coordinatorWake"]["commitments"] != json!(witness.commitments)
            || grant["owner"] != owner
            || grant["bindingRevision"] != scope.binding_revision
            || grant["revision"]
                .as_u64()
                .is_none_or(|revision| revision == 0)
            || grant["revoked"] != false
        {
            return None;
        }
        Some(Self {
            witness,
            delegation: request["delegation"].clone(),
            authorization_source: request["authorizationSource"].clone(),
            subject: grant["subject"]
                .as_str()
                .filter(|subject| !subject.is_empty())?
                .into(),
            tenant: grant.get("tenant")?.clone(),
        })
    }

    pub fn source_matches(&self, record: &Value) -> bool {
        let witness = &self.witness;
        let scope = &witness.scope;
        record["id"] == witness.source_assignment_id
            && record["request"]["projectPath"] == scope.project_path
            && record["request"]["coordinatorId"] == scope.coordinator_id
            && record["request"]["profile"]["mode"]
                .as_str()
                .is_some_and(|mode| mode != "coordinator")
            && record["request"]["delegation"] == self.delegation
            && record["request"]["authorizationSource"] == self.authorization_source
            && record["grant"]["owner"] == scope.owner
            && record["grant"]["bindingRevision"] == scope.binding_revision
            && record["grant"]["revision"] == witness.source_grant_revision
            && record["grant"]["revoked"] == false
            && record["grant"]["subject"] == self.subject
            && record["grant"].get("tenant") == Some(&self.tenant)
    }
}

impl DueWitness {
    pub fn valid(&self) -> bool {
        let mut titles = BTreeSet::new();
        self.scope.owner > 0
            && self.scope.binding_revision > 0
            && !self.scope.project_path.is_empty()
            && !self.scope.coordinator_id.is_empty()
            && self.board_version > 0
            && !self.source_assignment_id.is_empty()
            && self.source_grant_revision > 0
            && !self.source_attempt_id.is_empty()
            && !self.commitments.is_empty()
            && self.commitments.iter().all(|item| {
                !item.title.trim().is_empty() && item.due_at > 0 && titles.insert(&item.title)
            })
    }

    pub fn matches_board(&self, head: &Value, version: u64, now_ms: u64) -> bool {
        if version != self.board_version || head["scope"] != json!(self.scope) {
            return false;
        }
        let Some(pending) = pending(head) else {
            return false;
        };
        let eligible: BTreeSet<_> = pending
            .into_iter()
            .filter(|(_, due_at)| *due_at <= now_ms)
            .filter_map(|(index, due_at)| {
                head["commitments"][index]["title"]
                    .as_str()
                    .map(|title| (title, due_at))
            })
            .collect();
        self.commitments
            .iter()
            .all(|item| eligible.contains(&(item.title.as_str(), item.due_at)))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    pub user_id: u64,
    pub task_id: String,
    pub default_model: String,
}

impl Recovery {
    pub fn valid(&self) -> bool {
        self.user_id > 0 && task_id_is(&self.task_id, 24)
    }

    pub fn from_payload(payload: &Map<String, Value>) -> Option<Self> {
        let request: Self = serde_json::from_value(payload.get(RECOVERY)?.clone()).ok()?;
        (request.valid()
            && payload.get("user_id") == Some(&json!(request.user_id))
            && payload.get("namespace").and_then(Value::as_str)
                == Some(super::coordinator_board::namespace())
            && payload.get("key").and_then(Value::as_str) == Some(&request.task_id))
        .then_some(request)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetainedScope {
    project_path: String,
    coordinator_id: String,
    binding_revision: u64,
}

/// Identify a retained scheduler row by the historical owner, target and calendar digest.
pub fn retained_schedule(
    row: &Value,
    owner: u64,
    digest: impl FnOnce(&str) -> String,
) -> Option<(ReportScope, u64)> {
    let id = row["id"].as_str()?;
    if row["task_type"] != TASK_TYPE
        || row["user_id"] != owner
        || !(row["enabled"] == true || row["enabled"] == 1)
        || !task_id_is(id, 24)
    {
        return None;
    }
    let local = row["schedule"].as_str()?.strip_prefix("once:")?;
    if local.len() != 16 || local.as_bytes()[10] != b' ' {
        return None;
    }
    let at_ms = parse_timestamp_millis(&format!("{local}:00"))?;
    let retained: RetainedScope = serde_json::from_str(row["command"].as_str()?).ok()?;
    if row["target_conv_id"] != retained.coordinator_id
        || retained.project_path.is_empty()
        || retained.coordinator_id.is_empty()
        || retained.binding_revision == 0
    {
        return None;
    }
    let identity = super::router_report_notice::json_dumps_ascii_compact(&json!([
        owner,
        retained.coordinator_id,
        local,
    ]));
    if digest(&identity).get(..24) != id.strip_prefix(JOB_PREFIX) {
        return None;
    }
    Some((
        ReportScope {
            owner,
            project_path: retained.project_path,
            coordinator_id: retained.coordinator_id,
            binding_revision: retained.binding_revision,
        },
        at_ms,
    ))
}

fn task_id_is(id: &str, length: usize) -> bool {
    id.strip_prefix(JOB_PREFIX).is_some_and(|digest| {
        digest.len() == length
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub fn recovery_model<'a>(settings: &'a Value, default_model: &'a str) -> &'a str {
    settings["model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(default_model)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub contract: String,
    pub scope: ReportScope,
    pub minute_ms: u64,
    pub model: String,
}

impl Job {
    pub fn new(scope: &ReportScope, due_ms: u64, model: &str) -> Option<Self> {
        let minute_ms = minute(due_ms)?;
        let job = Self {
            contract: CONTRACT.into(),
            scope: scope.clone(),
            minute_ms,
            model: model.to_owned(),
        };
        job.valid().then_some(job)
    }

    pub fn valid(&self) -> bool {
        self.contract == CONTRACT
            && self.scope.owner > 0
            && self.scope.binding_revision > 0
            && !self.scope.project_path.is_empty()
            && !self.scope.coordinator_id.is_empty()
            && self.minute_ms > 0
            && self.minute_ms <= i64::MAX as u64
            && self.minute_ms % MINUTE_MS == 0
            && !self.model.trim().is_empty()
    }

    pub fn id(&self, digest: impl FnOnce(&str) -> String) -> String {
        let scope = &self.scope;
        format!(
            "{JOB_PREFIX}{}",
            digest(
                &json!([
                    scope.owner,
                    scope.project_path,
                    scope.coordinator_id,
                    scope.binding_revision,
                    self.minute_ms,
                ])
                .to_string()
            )
        )
    }

    pub fn schedule(&self, at_ms: u64) -> String {
        let seconds = (at_ms / 1000) as i64;
        let local = format_utc_iso8601(seconds + local_utc_offset_seconds(seconds));
        format!("once:{} {}", &local[..10], &local[11..16])
    }

    pub fn scheduler_row(&self, id: &str, now_ms: u64) -> Value {
        let now = format_utc_iso8601((now_ms / 1_000) as i64);
        json!({
            "task_id":id, "user_id":self.scope.owner, "name":"Coordinator commitment due",
            "task_type":TASK_TYPE, "schedule":self.schedule(self.minute_ms),
            "command":json!(self.scope).to_string(), "target_conv_id": self.scope.coordinator_id,
            "description":"Deliver commitments that came due on the bound Coordinator board.",
            "created_at":now, "updated_at":now,
        })
    }

    pub fn matches_scheduler(&self, row: &Value) -> bool {
        row["task_type"] == TASK_TYPE
            && row["target_conv_id"] == self.scope.coordinator_id
            && row["user_id"] == self.scope.owner
            && row["command"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                == Some(json!(self.scope))
    }

    pub fn principal(&self, tenant: Option<&str>) -> Value {
        json!({
            "kind":"system","subject_id":subject(self.scope.owner),
            "owner_user_id":self.scope.owner,"tenant_id":tenant,"scopes":[],
        })
    }

    pub fn reply_config(&self) -> Map<String, Value> {
        json!({"model":self.model,"tools":[],"autoTurnRetryMax":0})
            .as_object()
            .expect("deadline reply configuration")
            .clone()
    }
}

fn subject(owner: u64) -> String {
    format!("coordinator-commitments:{owner}")
}

pub fn is_resident_notice(principal: &Value, owner: u64) -> bool {
    principal["kind"] == "system"
        && principal["owner_user_id"] == owner
        && principal["subject_id"] == subject(owner)
        && principal["scopes"] == json!([])
}

pub fn matches_notice(turn: &Value, input: &Value) -> bool {
    turn["actor"] == "virtual_user"
        && turn["projection"]["origin"]["initiator"] == "proactive"
        && turn["projection"]["content"] == input["content"]
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub user_id: u64,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
}

impl Delivery {
    pub fn from_payload(payload: &Map<String, Value>) -> Option<Self> {
        let delivery: Self = serde_json::from_value(payload.get(DELIVERY)?.clone()).ok()?;
        (delivery.valid()
            && payload["user_id"] == delivery.user_id
            && payload["namespace"] == super::coordinator_board::namespace()
            && payload["key"] == delivery.task_id)
            .then_some(delivery)
    }

    pub fn valid(&self) -> bool {
        self.user_id > 0
            && task_id_is(&self.task_id, 64)
            && !self.worker_claim.worker_id.trim().is_empty()
            && self.worker_claim.worker_id.chars().count() <= 256
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
    }
}

/// The scheduler speaks the existing one-time minute calendar.
pub fn minute(ms: u64) -> Option<u64> {
    ms.checked_add(MINUTE_MS - 1)
        .map(|ms| ms / MINUTE_MS * MINUTE_MS)
}

/// An index into the head's receipt array. The board decides whether each
/// receipt still represents live work. Reading by board order preserves the
/// commitment cohort's stable command identity.
pub fn pending(head: &Value) -> Option<Vec<(usize, u64)>> {
    let Some(receipts) = head.get("commitments") else {
        return Some(Vec::new());
    };
    let receipts = receipts.as_array()?;
    let mut work = Vec::new();
    let mut seen = BTreeSet::new();
    for task in head["board"]["tasks"].as_array()? {
        if !matches!(task["status"].as_str(), Some("pending" | "in_progress"))
            || task.get("due").is_none()
        {
            continue;
        }
        let title = task["title"].as_str()?;
        if !seen.insert(title) {
            return None;
        }
        let (index, receipt) = receipts
            .iter()
            .enumerate()
            .find(|(_, receipt)| receipt["title"] == title)?;
        let due = receipt["dueAt"].as_u64()?;
        if receipt["state"] != "open" {
            return None;
        }
        if receipt["wake"]["dueAt"] != due {
            work.push((index, due));
        }
    }
    Some(work)
}

pub fn next(head: &Value) -> Option<Option<u64>> {
    Some(pending(head)?.iter().map(|(_, due)| *due).min())
}

pub fn notice(
    head: &Value,
    due: &[(usize, u64)],
    owner: u64,
    conversation: &str,
    digest: impl FnOnce(&str) -> String,
) -> (String, Value) {
    let mut lines = vec![
        NOTICE.to_owned(),
        "These task-board promises are due.".into(),
    ];
    let mut entries = Vec::new();
    for &(index, due_at) in due {
        let title = &head["commitments"][index]["title"];
        let date = format_utc_iso8601((due_at / 1000) as i64);
        lines.push(format!(
            "- \"{}\" — due {date}",
            title.as_str().unwrap_or_default()
        ));
        entries.push(json!({"title":title,"dueAt":due_at}));
    }
    lines.push(
        "Finish or report where the work stands. This wake grants no owner authority.".into(),
    );
    let command = format!(
        "commitment-due:{}",
        digest(&json!([owner, conversation, entries]).to_string())
    );
    (
        command,
        json!({"content":lines.join("\n"),"origin":{"initiator":"proactive"}}),
    )
}

pub fn mark_started(head: &mut Value, due: &[(usize, u64)], now_ms: u64, command: &str) {
    for &(index, due_at) in due {
        head["commitments"][index]["wake"] = json!({
            "dueAt":due_at,"at":now_ms,"via":"notice","commandId":command,"disposition":"started",
        });
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::*;

    fn hex_digest(text: &str) -> String {
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h1);
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        "salt".hash(&mut h2);
        text.hash(&mut h2);
        format!(
            "{:016x}{:016x}{:016x}{:016x}",
            h1.finish(),
            h2.finish(),
            h1.finish().rotate_left(13),
            h2.finish().rotate_right(7)
        )
    }

    fn sample_scope() -> ReportScope {
        ReportScope {
            owner: 7,
            project_path: "/repo".into(),
            coordinator_id: "coordinator-1".into(),
            binding_revision: 3,
        }
    }

    fn sample_board(scope: &ReportScope) -> Value {
        json!({
            "scope": scope,
            "board": {
                "tasks": [
                    {"title": "Deliver patch", "status": "in_progress", "due": "2026-12-01T10:00:00Z"},
                    {"title": "Done task", "status": "done", "due": "2026-12-01T09:00:00Z"},
                    {"title": "Later task", "status": "pending", "due": "2026-12-01T12:00:00Z"},
                ]
            },
            "commitments": [
                {"title": "Deliver patch", "dueAt": 1_700_000_000_000u64, "state": "open", "wake": null},
                {"title": "Later task", "dueAt": 1_700_000_600_000u64, "state": "open", "wake": null},
            ]
        })
    }

    #[test]
    fn pending_next_notice_mark_started_and_due_witness_board_matching() {
        let scope = sample_scope();
        let mut head = sample_board(&scope);

        assert_eq!(minute(0), Some(0));
        assert_eq!(minute(1), Some(MINUTE_MS));
        assert_eq!(minute(MINUTE_MS), Some(MINUTE_MS));
        assert_eq!(minute(u64::MAX), None);

        let items = pending(&head).expect("pending commitments");
        assert_eq!(items, vec![(0, 1_700_000_000_000), (1, 1_700_000_600_000)]);
        assert_eq!(next(&head), Some(Some(1_700_000_000_000)));

        let witness = DueWitness {
            scope: scope.clone(),
            board_version: 5,
            source_assignment_id: "assign-1".into(),
            source_grant_revision: 2,
            source_attempt_id: "att-1".into(),
            commitments: vec![DueCommitment {
                title: "Deliver patch".into(),
                due_at: 1_700_000_000_000,
            }],
        };
        assert!(witness.valid());
        assert!(witness.matches_board(&head, 5, 1_700_000_000_000));
        assert!(!witness.matches_board(&head, 4, 1_700_000_000_000));
        assert!(!witness.matches_board(&head, 5, 1_699_999_999_999));

        let (cmd, input) = notice(&head, &items[..1], 7, "coordinator-1", hex_digest);
        assert!(cmd.starts_with("commitment-due:"));
        assert!(input["content"].as_str().unwrap().contains("Deliver patch"));
        assert!(matches_notice(
            &json!({"actor": "virtual_user", "projection": input}),
            &input
        ));

        mark_started(&mut head, &items[..1], 1_700_000_001_000, &cmd);
        assert_eq!(
            pending(&head),
            Some(vec![(1, 1_700_000_600_000)]),
            "started commitment must no longer appear pending"
        );
    }

    #[test]
    fn proposed_wake_extracts_from_dispatch_and_verifies_source_record() {
        let scope = sample_scope();
        let witness = DueWitness {
            scope: scope.clone(),
            board_version: 5,
            source_assignment_id: "assign-worker".into(),
            source_grant_revision: 2,
            source_attempt_id: "att-worker".into(),
            commitments: vec![DueCommitment {
                title: "Deliver patch".into(),
                due_at: 1_700_000_000_000,
            }],
        };
        let delegation = json!({"attemptId": "att-worker", "policy": {"continuation": {"max": 1}}});
        let auth_source = json!({"conversationId": "coordinator-1", "turnId": "turn-1"});
        let wake_id = "assign-wake-1";
        let payload = json!({
            "head": {},
            "coordination_binding_version": 3,
            DUE_WITNESS: witness,
            "changes": [{
                "collection": "assignments",
                "id": hex_digest(wake_id),
                "expected_version": 0,
                "value": {
                    "record": {
                        "id": wake_id,
                        "execution": null,
                        "request": {
                            "coordinatorId": "coordinator-1",
                            "recipientId": "coordinator-1",
                            "projectPath": "/repo",
                            "profile": {"mode": "coordinator"},
                            "delegation": delegation,
                            "authorizationSource": auth_source,
                            "coordinatorWake": {
                                "reason": "commitment_due",
                                "commitments": witness.commitments,
                            }
                        },
                        "grant": {
                            "owner": 7,
                            "bindingRevision": 3,
                            "revision": 1,
                            "revoked": false,
                            "subject": "user-7",
                            "tenant": null,
                        }
                    }
                }
            }]
        })
        .as_object()
        .unwrap()
        .clone();

        let proposed = ProposedWake::from_dispatch(&payload, 7, "/repo", hex_digest)
            .expect("valid proposed wake");
        assert_eq!(proposed.subject, "user-7");

        let source_record = json!({
            "id": "assign-worker",
            "request": {
                "projectPath": "/repo",
                "coordinatorId": "coordinator-1",
                "profile": {"mode": "worker"},
                "delegation": delegation,
                "authorizationSource": auth_source,
            },
            "grant": {
                "owner": 7,
                "bindingRevision": 3,
                "revision": 2,
                "revoked": false,
                "subject": "user-7",
                "tenant": null,
            }
        });
        assert!(proposed.source_matches(&source_record));

        let mut revoked_source = source_record;
        revoked_source["grant"]["revoked"] = json!(true);
        assert!(!proposed.source_matches(&revoked_source));
    }

    #[test]
    fn job_delivery_recovery_and_retained_schedule_enforce_identities() {
        let scope = sample_scope();
        let job = Job::new(&scope, 1_700_000_000_001, "gpt-5").expect("valid job");
        assert_eq!(job.minute_ms % MINUTE_MS, 0);
        assert!(Job::new(&scope, 1_700_000_000_001, "   ").is_none());

        let jid = job.id(hex_digest);
        assert!(jid.starts_with(JOB_PREFIX));
        let row = job.scheduler_row(&jid, 1_700_000_000_000);
        assert!(job.matches_scheduler(&row));
        assert!(is_resident_notice(&job.principal(None), 7));
        assert!(!is_resident_notice(&job.principal(None), 8));
        assert_eq!(job.reply_config()["model"], "gpt-5");
        assert_eq!(
            recovery_model(&json!({"model": "  custom-m  "}), "default-m"),
            "custom-m"
        );
        assert_eq!(
            recovery_model(&json!({"model": "   "}), "default-m"),
            "default-m"
        );

        // Delivery from_payload enforces 64-hex task_id, scope, and worker claim.
        let delivery = Delivery {
            user_id: 7,
            task_id: jid.clone(),
            worker_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 4,
            },
        };
        assert!(delivery.valid());
        let delivery_payload = json!({
            "user_id": 7,
            "namespace": super::super::coordinator_board::namespace(),
            "key": jid,
            DELIVERY: delivery,
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(Delivery::from_payload(&delivery_payload).is_some());

        // Recovery & retained_schedule verify 24-hex historical task IDs.
        let local = "2026-12-01 10:30";
        let identity = super::super::router_report_notice::json_dumps_ascii_compact(&json!([
            7,
            "coordinator-1",
            local,
        ]));
        let legacy_id = format!("{JOB_PREFIX}{}", &hex_digest(&identity)[..24]);
        let recovery = Recovery {
            user_id: 7,
            task_id: legacy_id.clone(),
            default_model: "gpt-5".into(),
        };
        let rec_payload = json!({
            "user_id": 7,
            "namespace": super::super::coordinator_board::namespace(),
            "key": legacy_id,
            RECOVERY: recovery,
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(Recovery::from_payload(&rec_payload).is_some());

        let legacy_row = json!({
            "id": legacy_id,
            "task_type": TASK_TYPE,
            "user_id": 7,
            "enabled": 1,
            "schedule": format!("once:{local}"),
            "target_conv_id": "coordinator-1",
            "command": json!({"projectPath": "/repo", "coordinatorId": "coordinator-1", "bindingRevision": 3}).to_string(),
        });
        let (parsed_scope, at_ms) =
            retained_schedule(&legacy_row, 7, hex_digest).expect("valid retained schedule");
        assert_eq!(json!(parsed_scope), json!(scope));
        assert!(at_ms > 0);
        assert!(retained_schedule(&legacy_row, 8, hex_digest).is_none());
    }
}
