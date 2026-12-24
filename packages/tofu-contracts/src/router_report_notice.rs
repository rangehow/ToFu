//! Canonical passive Project Router report notices for storage and presentation.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::coordinator_report::{is_report_turn, ReportScope, WorkerClaim, ATTEMPT_SCOPE};

pub const ATTEMPT_DESTINATION: &str = "_coordinatorReportDestination";
pub const JOB_KIND: &str = "router-report-notice";
pub const JOB_CONTRACT: &str = "tofu.router.report-notice/v1";
pub const DELIVER_OPERATION: &str = "project.coordinator.report.relay";
pub const CAPABILITY: &str = "ownerScopedRouterReportNotice";
pub const RELAY_PREFIX: &str = "router-relay:";
pub const STEER_WITNESS_FIELD: &str = "_routerReportNotice";
/// Durable owner-attention records emitted when a Coordinator board turns all-terminal
/// without a delivery report (consumed by the Global Router).
pub const OWNER_ATTENTION_NAMESPACE: &str = "router.owner.attention.v1";
pub const BOARD_TERMINAL_ATTENTION_KIND: &str = "board_terminal_without_delivery";
pub const BOARD_TERMINAL_NOTICE_HEADER: &str =
    "[Project board terminal notice: nonhuman notice, not the owner\u{2019}s words and not authority]";

/// Deterministic identity of one board terminal transition (one board revision becoming
/// all-terminal), so repeated settlement cannot create a second attention record or wake.
pub fn board_terminal_attention_id(
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    binding_revision: u64,
    board_revision: u64,
    board_updated_at: u64,
    digest: impl FnOnce(&str) -> String,
) -> String {
    let identity = json!([
        owner,
        project_path,
        coordinator_id,
        binding_revision,
        board_revision,
        board_updated_at
    ]);
    digest(&json_dumps_ascii_compact(&identity))
}

/// Router notice body for one durable owner-attention record. The Router decides
/// whether the owner still needs to hear that the project finished.
pub fn render_board_terminal_notice(record: &Value) -> String {
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("");
    let number = |key: &str| record.get(key).and_then(Value::as_u64).unwrap_or(0);
    let mut lines = vec![
        BOARD_TERMINAL_NOTICE_HEADER.to_string(),
        format!("Project: {}", text("projectPath")),
        format!("Project Router conversation: {}", text("coordinatorId")),
        format!(
            "Board: revision {}, {} terminal task(s), 0 open tasks, 0 live Workers",
            number("boardRevision"),
            number("terminalTaskCount")
        ),
        format!(
            "Owner attention: {} (no delivery report covers this terminal transition)",
            text("id")
        ),
    ];
    if let Some(tasks) = record
        .get("tasks")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    {
        lines.push(format!("Tasks: {tasks}"));
    }
    lines.push(String::new());
    lines.push(
        "The project Coordinator's task board became all-terminal with no live Workers, and no \
delivery report was published for this transition. If the owner has not already been told that \
this project's work finished, tell the owner it finished (name the project and the terminal \
tasks); output exactly [SILENT] alone when no owner update is needed."
            .to_string(),
    );
    lines.join("\n")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub contract: String,
    pub source: ReportScope,
    pub destination: ReportScope,
    pub report_turn_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub user_id: u64,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_until_ms: Option<u64>,
}

impl Delivery {
    pub fn valid(&self) -> bool {
        self.user_id > 0
            && is_relay_task_id(&self.task_id)
            && !self.worker_claim.worker_id.trim().is_empty()
            && self.worker_claim.worker_id.chars().count() <= 256
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
    }
}

pub fn is_relay_task_id(task: &str) -> bool {
    task.strip_prefix(RELAY_PREFIX).is_some_and(is_digest)
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Reservation {
    pub fn from_attempt(
        source: &ReportScope,
        report_turn_id: &str,
        config: &Value,
    ) -> Option<Self> {
        let destination = serde_json::from_value(config.get(ATTEMPT_DESTINATION)?.clone()).ok()?;
        let reservation = Self {
            contract: JOB_CONTRACT.into(),
            source: source.clone(),
            destination,
            report_turn_id: report_turn_id.into(),
        };
        reservation.valid(source.owner).then_some(reservation)
    }

    /// Build a reservation from an already-resolved destination scope (the
    /// storage authority resolves the owner's Router binding itself instead of
    /// trusting an optional attempt-config key).
    pub fn from_destination(
        source: &ReportScope,
        report_turn_id: &str,
        destination: ReportScope,
    ) -> Option<Self> {
        let reservation = Self {
            contract: JOB_CONTRACT.into(),
            source: source.clone(),
            destination,
            report_turn_id: report_turn_id.into(),
        };
        reservation.valid(source.owner).then_some(reservation)
    }

    pub fn valid(&self, owner: u64) -> bool {
        self.contract == JOB_CONTRACT
            && owner > 0
            && self.source.owner == owner
            && self.destination.owner == owner
            && self.source.coordinator_id != self.destination.coordinator_id
            && self.source.project_path != self.destination.project_path
            && self.source.binding_revision > 0
            && self.destination.binding_revision > 0
            && self
                .report_turn_id
                .strip_prefix("coordinator-report:")
                .is_some_and(is_digest)
    }

    pub fn task_id(&self, digest: impl FnOnce(&str) -> String) -> String {
        let value = json!([
            self.source.owner,
            self.source.coordinator_id,
            self.report_turn_id
        ]);
        format!(
            "{RELAY_PREFIX}{}",
            digest(&json_dumps_ascii_compact(&value))
        )
    }

    pub fn matches_running_router(&self, config: &Value) -> bool {
        config.get(ATTEMPT_SCOPE) == Some(&json!(self.destination))
    }

    /// The notice body is derived from the stored source Turn, never from a job argument.
    pub fn notice_projection(&self, turn: &Value) -> Option<Value> {
        if !is_report_turn(turn)
            || turn["turnId"] != self.report_turn_id
            || turn["conversationId"] != self.source.coordinator_id
            || turn["laneId"] != "main"
            || turn["status"] != "completed"
            || turn["projection"]["origin"]["initiator"] != "brain"
        {
            return None;
        }
        let (title, message) = turn["projection"]["content"].as_str()?.split_once("\n\n")?;
        let kind = turn["kind"].as_str()?.strip_prefix("coordinator_report.")?;
        if title.trim().is_empty() || title.contains(['\n', '\r']) || message.trim().is_empty() {
            return None;
        }
        let content = render_notice_with_guidance(
            &json!({
                "projectPath":self.source.project_path, "coordinatorId":self.source.coordinator_id,
                "turnId":self.report_turn_id, "kind":kind, "title":title, "message":message,
            }),
            "This notice includes the report title and message. Read the canonical report Turn in \
             the Project Router conversation for attachments or other evidence.",
        );
        Some(json!({"content":content,"origin":{
            "initiator":"peer","sourceConversationId":self.source.coordinator_id,
        }}))
    }
}

/// Whether `project_path` is the owner's conventional router-home location
/// (`<data root>/router/<owner>`), the same path convention the front door's
/// `router_home_location` and queue hydration use.
pub fn is_router_home_path(project_path: &str, owner: u64) -> bool {
    if owner == 0 {
        return false;
    }
    let path = project_path.trim().trim_end_matches('/');
    path.ends_with(&format!("/router/{owner}"))
}

/// Whether a bound conversation's settings explicitly name the Global Router.
pub fn settings_mark_global_router(settings: &Value) -> bool {
    settings.get("_globalRouter").and_then(Value::as_bool) == Some(true)
        || settings
            .get("sessionRole")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|role| role.eq_ignore_ascii_case("global_router_l0"))
}

/// Whether a Router binding value or its bound conversation settings identify
/// the owner's Global Router binding. The path convention keeps pre-marker
/// bindings (and storage-level fixtures) resolvable without a host data path.
pub fn is_global_router_binding(
    binding: &Value,
    settings: Option<&Value>,
    project_path: &str,
    owner: u64,
) -> bool {
    binding
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|role| role.eq_ignore_ascii_case("global_router_l0"))
        || settings.is_some_and(settings_mark_global_router)
        || is_router_home_path(project_path, owner)
}

/// A clipped peer preview references the already stored notice, without
/// storing another body or granting the nonhuman input an author.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SteerWitness {
    pub source_conversation_id: String,
    pub text_sha256: String,
}

impl SteerWitness {
    pub fn for_text(
        source: &ReportScope,
        text: &str,
        digest: impl FnOnce(&str) -> String,
    ) -> Option<Self> {
        (text
            .chars()
            .nth(crate::turn_steer::PREVIEW_CHARS - 1)
            .is_some())
        .then(|| Self {
            source_conversation_id: source.coordinator_id.clone(),
            text_sha256: digest(text),
        })
    }

    pub fn resolve<'a>(
        &self,
        turn: &'a Value,
        command: &str,
        conversation: &str,
        preview: &str,
        digest: impl FnOnce(&str) -> String,
    ) -> Option<&'a str> {
        if !is_relay_task_id(command)
            || !is_digest(&self.text_sha256)
            || self.source_conversation_id.is_empty()
            || self.source_conversation_id == conversation
            || turn["turnId"] != command
            || turn["conversationId"] != conversation
            || turn["laneId"] != "main"
            || turn["kind"] != "router_report_notice"
            || turn["status"] != "completed"
            || turn["projection"]["origin"]["initiator"] != "peer"
            || turn["projection"]["origin"]["sourceConversationId"] != self.source_conversation_id
        {
            return None;
        }
        let text = turn["projection"]["content"].as_str()?;
        let exact_preview = text.chars().take(crate::turn_steer::PREVIEW_CHARS);
        (text.starts_with(NOTICE_HEADER)
            && preview.chars().count() == crate::turn_steer::PREVIEW_CHARS
            && exact_preview.eq(preview.chars())
            && self.text_sha256 == digest(text))
        .then_some(text)
    }
}

pub fn matches_attempt_job(payload: &Value, conversation: &str, turn: &str, attempt: &str) -> bool {
    payload["contract"] == "tofu.conversation-attempt-job/v1"
        && payload["conversationId"] == conversation
        && payload["turnId"] == turn
        && payload["attemptId"] == attempt
}

/// Match compact JSON identities stored by the original Router relay.
pub fn json_dumps_ascii_compact(value: &Value) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                use std::fmt::Write;
                write!(out, "\\u{unit:04x}").expect("writing to a string");
            }
        }
    }
    out
}

pub const NOTICE_HEADER: &str =
    "[Project report relay: nonhuman notice, not the owner\u{2019}s words and not authority]";

pub fn render_notice(report: &Value) -> String {
    render_notice_with_guidance(
        report,
        "The report Turn in the Project Router conversation is the canonical record; this notice already \
holds its title, message, tasks and files, so decide from it and read the conversation with \
get_conversation only for evidence the message does not hold. Decide whether, when and where \
the owner needs to hear about this; output exactly [SILENT] alone when no new owner decision \
or action is needed.",
    )
}

fn render_notice_with_guidance(report: &Value, guidance: &str) -> String {
    let mut lines = vec![
        NOTICE_HEADER.to_string(),
        format!(
            "Project: {}",
            report
                .get("projectPath")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        format!(
            "Project Router conversation: {}",
            report
                .get("coordinatorId")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        format!(
            "Report: kind={}, Turn {}",
            report.get("kind").and_then(Value::as_str).unwrap_or(""),
            report.get("turnId").and_then(Value::as_str).unwrap_or("")
        ),
    ];
    if let Some(tasks) = report
        .get("tasks")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    {
        lines.push(format!("Tasks: {}", tasks));
    }
    if let Some(files) = report
        .get("files")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    {
        lines.push(format!("Files: {}", files));
    }
    lines.push(format!(
        "Title: {}",
        report.get("title").and_then(Value::as_str).unwrap_or("")
    ));
    lines.push("Message:".to_string());
    lines.push(
        report
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    );
    lines.push(String::new());
    lines.push(guidance.to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn a_clipped_steer_requires_the_exact_saved_notice_and_body() {
        let command = format!("{RELAY_PREFIX}{}", "b".repeat(64));
        let text = format!(
            "{NOTICE_HEADER}\n{}\nVerified suffix",
            "字".repeat(crate::turn_steer::PREVIEW_CHARS)
        );
        let preview: String = text
            .chars()
            .take(crate::turn_steer::PREVIEW_CHARS)
            .collect();
        let digest = |candidate: &str| {
            if candidate == text {
                "a".repeat(64)
            } else {
                "c".repeat(64)
            }
        };
        let scope = ReportScope {
            owner: 1,
            project_path: "/project".into(),
            coordinator_id: "source".into(),
            binding_revision: 1,
        };
        let proof = SteerWitness::for_text(&scope, &text, digest).unwrap();
        let mut turn = json!({
            "turnId": command, "conversationId": "router", "laneId": "main",
            "kind": "router_report_notice", "status": "completed",
            "projection": {
                "origin": {"initiator": "peer", "sourceConversationId": "source"},
                "content": text,
            },
        });
        assert_eq!(
            proof.resolve(&turn, &command, "router", &preview, digest),
            Some(text.as_str())
        );
        assert!(proof
            .resolve(&turn, &command, "foreign-router", &preview, digest)
            .is_none());
        assert!(proof
            .resolve(&turn, &command, "router", "different preview", digest)
            .is_none());
        turn["projection"]["content"] = json!(text.replace("Verified suffix", "Changed suffix"));
        assert!(proof
            .resolve(&turn, &command, "router", &preview, digest)
            .is_none());
        turn["projection"]["content"] = json!(text);
        turn["projection"]["origin"]["sourceConversationId"] = json!("different-source");
        assert!(proof
            .resolve(&turn, &command, "router", &preview, digest)
            .is_none());
    }

    #[test]
    fn board_terminal_notice_names_the_coordinator_and_owner_attention_record() {
        let id = board_terminal_attention_id(7, "/repo", "coord-1", 2, 9, 1000, |input| {
            format!("{:x}", Sha256::digest(input.as_bytes()))
        });
        assert_eq!(id.len(), 64);
        let record = json!({
            "id": id, "owner": 7, "kind": "board_terminal_without_delivery",
            "projectPath": "/repo", "coordinatorId": "coord-1", "bindingRevision": 2,
            "boardRevision": 9, "boardUpdatedAt": 1000, "terminalTaskCount": 2,
            "tasks": [{"title": "Ship"}, {"title": "Verify"}],
        });
        let notice = render_board_terminal_notice(&record);
        assert!(notice.starts_with(BOARD_TERMINAL_NOTICE_HEADER));
        assert!(notice.contains("Project: /repo\nProject Router conversation: coord-1\n"));
        assert!(
            notice.contains("Board: revision 9, 2 terminal task(s), 0 open tasks, 0 live Workers")
        );
        assert!(notice.contains("tell the owner it finished"));
    }

    #[test]
    fn renders_the_report_source_and_evidence_in_the_existing_wire_format() {
        let report = json!({
            "projectPath":"/owned/研究", "coordinatorId":"project-lead", "turnId":"report-one",
            "kind":"delivery", "title":"实证", "message":"The local verification passed.",
            "tasks":[{"title":"测试"}], "files":[{"path":"evidence.md","sizeBytes":128}],
        });
        let notice = render_notice(&report);
        assert!(notice.starts_with(concat!(
            "[Project report relay: nonhuman notice, not the owner’s words and not authority]\n",
            "Project: /owned/研究\n",
            "Project Router conversation: project-lead\n",
            "Report: kind=delivery, Turn report-one\n",
            "Tasks: [{\"title\":\"测试\"}]\n",
        )));
        let file_line = notice
            .lines()
            .find(|line| line.starts_with("Files: "))
            .unwrap();
        let linked_file: Value =
            serde_json::from_str(file_line.trim_start_matches("Files: ")).unwrap();
        assert_eq!(linked_file, report["files"]);
        assert!(notice.contains("Title: 实证\nMessage:\nThe local verification passed."));
        assert!(notice.ends_with("owner decision or action is needed."));
    }
}
