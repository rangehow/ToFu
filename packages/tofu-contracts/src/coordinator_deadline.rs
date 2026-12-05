//! Durable, scoped scheduler work for a Coordinator's promised deadline.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use super::coordinator_report::{ReportScope, WorkerClaim};
use super::utc::{format_utc_iso8601, local_utc_offset_seconds};

pub const CAPABILITY: &str = "ownerScopedCoordinatorDeadline";
pub const DELIVERY: &str = "coordinator_deadline_delivery";
pub const TASK_TYPE: &str = "coordinator_commitment_due";
pub const JOB_KIND: &str = "coordinator-commitment-due";
pub const CONTRACT: &str = "tofu.coordinator-commitment-due/v1";
pub const JOB_PREFIX: &str = "commitment-due-";
pub const MINUTE_MS: u64 = 60_000;
pub const NOTICE: &str =
    "[Commitment due: nonhuman notice, not the owner’s words and not authority]";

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
            && self.task_id.strip_prefix(JOB_PREFIX).is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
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
