//! Audited owner-scoped Coordinator revival & readiness-probe wake route:
//! `POST /api/v4/project/coordination/progress/revive`.
//!
//! Enforces explicit `owner_id` + default-deny scope authz (`conversations`),
//! cross-checks live open `ask_human` questions and authoritative Worker
//! liveness (`load_live_assignment_snapshot`), selects actionable or
//! recheckable open tasks (`ready_to_dispatch`, `dangling_decision`,
//! `orphaned_dispatch`, `external_resource`), wakes an idle Coordinator via
//! `DispatchEffectPort::wake_coordinator` with a structured directive naming
//! every targeted task, and writes a durable audit record.

use super::progress_prune::load_live_assignment_snapshot;
use super::*;
use crate::routes::sorted_json_sha256_hex;
use tofu_turn_lifecycle::progress::{classify_pending_wait_kind, PendingWaitKind};
use tofu_turn_lifecycle::task_history::{
    plan_transition_in_memory, progress_head_key as canonical_head_key,
};

const REVIVE_AUDIT_NAMESPACE: &str = "project.coordinator.revive_audit.v1";
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn progress_revive_audit_command_id(
    owner: i64,
    request_id: &str,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("progress-revive-audit:{request_id}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        let req_digest = sha256_hex(request_id.as_bytes());
        format!("progress-revive-audit:{owner}:{req_digest}:{digest}")
    };
    (payload_out, cmd_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviveMode {
    All,
    ReadyToDispatch,
    DanglingDecision,
    OrphanedDispatch,
    ExternalResource,
    OwnerAction,
}

impl ReviveMode {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("all") => Ok(Self::All),
            Some("ready_to_dispatch") => Ok(Self::ReadyToDispatch),
            Some("dangling_decision") => Ok(Self::DanglingDecision),
            Some("orphaned_dispatch") => Ok(Self::OrphanedDispatch),
            Some("external_resource") => Ok(Self::ExternalResource),
            Some("owner_action") => Ok(Self::OwnerAction),
            Some(other) => Err(format!(
                "Invalid mode '{other}'; expected one of all, ready_to_dispatch, dangling_decision, orphaned_dispatch, external_resource, owner_action"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ReadyToDispatch => "ready_to_dispatch",
            Self::DanglingDecision => "dangling_decision",
            Self::OrphanedDispatch => "orphaned_dispatch",
            Self::ExternalResource => "external_resource",
            Self::OwnerAction => "owner_action",
        }
    }

    fn matches(self, kind: PendingWaitKind) -> bool {
        match self {
            Self::All => kind.is_revivable(),
            Self::ReadyToDispatch => kind == PendingWaitKind::ReadyToDispatch,
            Self::DanglingDecision => kind == PendingWaitKind::DanglingDecision,
            Self::OrphanedDispatch => kind == PendingWaitKind::OrphanedDispatch,
            Self::ExternalResource => kind == PendingWaitKind::ExternalResource,
            Self::OwnerAction => kind == PendingWaitKind::OwnerAction,
        }
    }
}

#[derive(Debug)]
struct ReviveRequest {
    project: String,
    task_keys: HashSet<String>,
    mode: ReviveMode,
    reason: Option<String>,
}

fn parse_revive_request(obj: &Map<String, Value>) -> Result<ReviveRequest, String> {
    const ALLOWED: [&str; 4] = ["path", "task_keys", "mode", "reason"];
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(format!("Unexpected field: {key}"));
        }
    }
    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "path is required".to_owned())?;
    if raw_path.chars().count() > 4096 {
        return Err("path must contain 1–4096 characters".to_owned());
    }
    let project = normalize_project_path(raw_path);
    if project.is_empty() {
        return Err("path is required".to_owned());
    }
    let mode = match obj.get("mode") {
        None | Some(Value::Null) => ReviveMode::All,
        Some(Value::String(s)) => ReviveMode::parse(Some(s.trim()))?,
        Some(_) => return Err("mode must be a string".to_owned()),
    };
    let mut task_keys = HashSet::new();
    if let Some(raw_keys) = obj.get("task_keys") {
        let Some(arr) = raw_keys.as_array() else {
            return Err("task_keys must be an array of task history keys".to_owned());
        };
        for item in arr {
            let Some(k) = item.as_str().map(str::trim) else {
                return Err("task_keys entries must be strings".to_owned());
            };
            if k.len() != 32 || !k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(format!("Invalid task key: {k}"));
            }
            task_keys.insert(k.to_owned());
        }
    }
    let reason = match obj.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.contains(['\r', '\n']) || trimmed.chars().count() > 240
            {
                return Err(
                    "reason must be a non-empty single-line string (<=240 chars)".to_owned(),
                );
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err("reason must be a string".to_owned()),
    };
    Ok(ReviveRequest {
        project,
        task_keys,
        mode,
        reason,
    })
}

struct TargetedTask {
    key: String,
    title: String,
    kind: PendingWaitKind,
    detail: String,
}

fn build_revive_directive(
    project: &str,
    owner_reason: Option<&str>,
    targets: &[TargetedTask],
) -> String {
    let mut lines = vec![format!(
        "[Owner-triggered Coordinator revival for {project}]"
    )];
    if let Some(r) = owner_reason {
        lines.push(format!("Reason: {r}"));
    }
    let ready: Vec<&TargetedTask> = targets
        .iter()
        .filter(|t| t.kind == PendingWaitKind::ReadyToDispatch)
        .collect();
    let dangling: Vec<&TargetedTask> = targets
        .iter()
        .filter(|t| t.kind == PendingWaitKind::DanglingDecision)
        .collect();
    let orphaned: Vec<&TargetedTask> = targets
        .iter()
        .filter(|t| t.kind == PendingWaitKind::OrphanedDispatch)
        .collect();
    let external: Vec<&TargetedTask> = targets
        .iter()
        .filter(|t| t.kind == PendingWaitKind::ExternalResource)
        .collect();
    let owner_action: Vec<&TargetedTask> = targets
        .iter()
        .filter(|t| t.kind == PendingWaitKind::OwnerAction)
        .collect();

    if !ready.is_empty() {
        lines.push(
            "Ready-to-dispatch tasks (dispatch Workers in parallel now or close if done):"
                .to_owned(),
        );
        for t in &ready {
            lines.push(format!(
                "- [ready_to_dispatch] {} ({}) — {}",
                t.title, t.key, t.detail
            ));
        }
    }
    if !dangling.is_empty() {
        lines.push("Dangling decision tasks (questionId matches NO live ask_human card — either open a real ask_human card now if owner input is genuinely needed, or unblock and dispatch immediately):".to_owned());
        for t in &dangling {
            lines.push(format!(
                "- [dangling_decision] {} ({}) — {}",
                t.title, t.key, t.detail
            ));
        }
    }
    if !orphaned.is_empty() {
        lines.push("Orphaned dispatch tasks (zero live Worker running — re-dispatch a fresh Worker or clean up/close the row):".to_owned());
        for t in &orphaned {
            lines.push(format!(
                "- [orphaned_dispatch] {} ({}) — {}",
                t.title, t.key, t.detail
            ));
        }
    }
    if !external.is_empty() {
        lines.push("Actionable external-resource waits (run each proving read-only check now; if ready, resume immediately; if permanently unavailable, mark unavailable: true with limit or archive with prune_limits):".to_owned());
        for t in &external {
            lines.push(format!(
                "- [external_resource] {} ({}) — {}",
                t.title, t.key, t.detail
            ));
        }
    }
    if !owner_action.is_empty() {
        lines.push("Owner-confirmed prerequisite tasks (the owner reported completing or clearing the external prerequisite; re-run the proving check now and resume or update the board immediately):".to_owned());
        for t in &owner_action {
            lines.push(format!(
                "- [owner_action] {} ({}) — {}",
                t.title, t.key, t.detail
            ));
        }
    }
    lines.push(String::new());
    lines.push(
        "Take concrete action now and update your task board (`update_task_progress`) with verified live blockers, real ask_human IDs, or fresh Worker assignments."
            .to_owned(),
    );
    lines.join("\n")
}

pub(super) async fn handle_coordination_progress_revive(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let body_obj = match parse_json_body(body, headers, true, true, None) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let req = match parse_revive_request(&body_obj) {
        Ok(r) => r,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let binding = match read_coordination_binding(routes, owner, &req.project).await {
        Ok(b) => b,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    if binding.availability != "available" || binding.conversation_id.is_empty() {
        return v4_conflict(
            method,
            "Project Coordinator is unavailable or unbound",
            path,
            request_id,
        );
    }

    let head_key = canonical_head_key(owner as u64, &req.project);
    let (raw_head_res, live_snap_res, (_open_qs, active_question_ids)) = tokio::join!(
        routes.query(
            "record.get",
            Map::from_iter([
                (
                    "namespace".to_owned(),
                    Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
                ),
                ("key".to_owned(), Value::String(head_key)),
                ("user_id".to_owned(), Value::from(owner)),
            ]),
        ),
        load_live_assignment_snapshot(routes, owner, &req.project, &binding),
        load_coordinator_open_questions(routes, owner, &binding.conversation_id),
    );
    let raw_head = match raw_head_res {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let live_snap = match live_snap_res {
        Ok(snap) => snap,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let zero_counts = json!({
        "readyToDispatch": 0,
        "danglingDecision": 0,
        "orphanedDispatch": 0,
        "externalResource": 0,
        "ownerAction": 0,
    });

    // If the Coordinator is already actively executing a turn, do not duplicate-wake.
    if live_snap
        .active_conversation_ids
        .contains(&binding.conversation_id)
    {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "woke": false,
                "disposition": "already_running",
                "conversationId": binding.conversation_id,
                "projectPath": req.project,
                "targetedCount": 0,
                "counts": zero_counts,
                "targetedTitles": [],
            }),
            request_id,
        );
    }

    let scope_json = json!({
        "owner": owner,
        "projectPath": req.project,
        "coordinatorId": binding.conversation_id,
        "bindingRevision": binding.revision,
    });
    let head_val = raw_head.get("value").cloned().unwrap_or(Value::Null);
    let board = if head_val.get("scope") == Some(&scope_json) {
        head_val.get("board").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if tasks.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "woke": false,
                "disposition": "nothing_to_revive",
                "conversationId": binding.conversation_id,
                "projectPath": req.project,
                "targetedCount": 0,
                "counts": zero_counts,
                "targetedTitles": [],
            }),
            request_id,
        );
    }
    let task_keys: Vec<String> = match head_val
        .get("taskKeys")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() == tasks.len())
    {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        None => plan_transition_in_memory(&Value::Null, &[], &board, &Map::new(), false),
    };

    let mut targets: Vec<TargetedTask> = Vec::new();
    for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
        if !req.task_keys.is_empty() && !req.task_keys.contains(tkey) {
            continue;
        }
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let title = task
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let blocker = task.get("blocker").and_then(Value::as_object);
        let bkind = blocker
            .and_then(|b| b.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let classified: Option<(PendingWaitKind, String)> = if status == "pending" {
            let wk = classify_pending_wait_kind(
                task,
                Some(&active_question_ids),
                Some(&live_snap.live_assignment_ids),
                None,
                None,
            );
            if req.mode.matches(wk) {
                let detail = match wk {
                    PendingWaitKind::ReadyToDispatch => blocker
                        .and_then(|b| b.get("action"))
                        .and_then(Value::as_str)
                        .map(|s| format!("next_action: {s}"))
                        .unwrap_or_else(|| "ready to dispatch".to_owned()),
                    PendingWaitKind::DanglingDecision => {
                        let qid = blocker
                            .and_then(|b| b.get("questionId"))
                            .and_then(Value::as_str)
                            .unwrap_or("(missing)");
                        let q = blocker
                            .and_then(|b| b.get("question"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if q.is_empty() {
                            format!("unlinked questionId={qid}")
                        } else {
                            format!("unlinked questionId={qid}; question: {q}")
                        }
                    }
                    PendingWaitKind::OrphanedDispatch => {
                        let aid = blocker
                            .and_then(|b| b.get("assignmentId"))
                            .and_then(Value::as_str)
                            .unwrap_or("(missing)");
                        format!("dead/missing assignmentId={aid}")
                    }
                    PendingWaitKind::ExternalResource | PendingWaitKind::OwnerAction => {
                        let res = blocker
                            .and_then(|b| b.get("resource"))
                            .and_then(Value::as_str)
                            .unwrap_or("external resource");
                        let chk = blocker
                            .and_then(|b| b.get("check"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if chk.is_empty() {
                            format!("resource={res}")
                        } else {
                            format!("resource={res}; check={chk}")
                        }
                    }
                    _ => String::new(),
                };
                Some((wk, detail))
            } else {
                None
            }
        } else if status == "in_progress" {
            let blocker_aid = blocker
                .filter(|_| bkind == "active_dispatch")
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let has_live = blocker_aid
                .is_some_and(|aid| live_snap.live_assignment_ids.contains(aid))
                || live_snap.live_task_keys.contains(tkey);
            let is_orphaned =
                !has_live && (blocker_aid.is_some() || live_snap.orphaned_task_keys.contains(tkey));
            if is_orphaned && req.mode.matches(PendingWaitKind::OrphanedDispatch) {
                let aid = blocker_aid.unwrap_or("(unlinked)");
                Some((
                    PendingWaitKind::OrphanedDispatch,
                    format!("in_progress with dead/missing assignmentId={aid}"),
                ))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((kind, detail)) = classified {
            targets.push(TargetedTask {
                key: tkey.clone(),
                title,
                kind,
                detail,
            });
        }
    }

    if targets.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "woke": false,
                "disposition": "nothing_to_revive",
                "conversationId": binding.conversation_id,
                "projectPath": req.project,
                "targetedCount": 0,
                "counts": zero_counts,
                "targetedTitles": [],
            }),
            request_id,
        );
    }

    let Some(port) = routes.dispatch_effects() else {
        return v4_native_runtime_unavailable(
            method,
            "Coordinator wake port is unavailable in this host process",
            path,
            request_id,
        );
    };

    let mut ready_count = 0usize;
    let mut dangling_count = 0usize;
    let mut orphaned_count = 0usize;
    let mut external_count = 0usize;
    let mut owner_action_count = 0usize;
    let mut targeted_titles = Vec::with_capacity(targets.len());
    let mut targeted_keys = Vec::with_capacity(targets.len());
    for t in &targets {
        match t.kind {
            PendingWaitKind::ReadyToDispatch => ready_count += 1,
            PendingWaitKind::DanglingDecision => dangling_count += 1,
            PendingWaitKind::OrphanedDispatch => orphaned_count += 1,
            PendingWaitKind::ExternalResource => external_count += 1,
            PendingWaitKind::OwnerAction => owner_action_count += 1,
            _ => {}
        }
        targeted_titles.push(t.title.clone());
        targeted_keys.push(t.key.clone());
    }

    let directive = build_revive_directive(&req.project, req.reason.as_deref(), &targets);
    let now_ms = now_millis();
    let wake_key = format!(
        "owner-revive:{}:{now_ms}",
        &sha256_hex(request_id.as_bytes())[..12]
    );
    let wake_project = req.project.clone();
    let wake_conv = binding.conversation_id.clone();
    let wake_key_owned = wake_key.clone();
    let directive_owned = directive.clone();
    let wake_res = crate::spawn_blocking(move || {
        port.wake_coordinator(
            owner,
            &wake_project,
            &wake_conv,
            &wake_key_owned,
            &directive_owned,
        )
    })
    .await;

    match wake_res {
        Ok(Ok(outcome)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &req.project,
                &binding.conversation_id,
                &wake_key,
                outcome.as_str(),
                "owner_revive",
                None,
            );
        }
        Ok(Err(err)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &req.project,
                &binding.conversation_id,
                &wake_key,
                "error",
                "owner_revive",
                Some(&err),
            );
            return v4_internal_error(
                method,
                &format!("Failed to wake Coordinator: {err}"),
                path,
                request_id,
            );
        }
        Err(err) => {
            let message = format!("Coordinator wake task failed: {err}");
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &req.project,
                &binding.conversation_id,
                &wake_key,
                "error",
                "owner_revive",
                Some(&message),
            );
            return v4_internal_error(method, &message, path, request_id);
        }
    }

    let counts_json = json!({
        "readyToDispatch": ready_count,
        "danglingDecision": dangling_count,
        "orphanedDispatch": orphaned_count,
        "externalResource": external_count,
        "ownerAction": owner_action_count,
    });
    let audit_record = json!({
        "owner": owner,
        "projectPath": req.project,
        "conversationId": binding.conversation_id,
        "bindingRevision": binding.revision,
        "mode": req.mode.as_str(),
        "reason": req.reason,
        "wakeKey": wake_key,
        "wokeAtMs": now_ms,
        "targetedCount": targets.len(),
        "targetedTaskKeys": targeted_keys,
        "targetedTitles": targeted_titles,
        "counts": counts_json,
    });
    let audit_put = Map::from_iter([
        (
            "namespace".to_owned(),
            Value::String(REVIVE_AUDIT_NAMESPACE.to_owned()),
        ),
        (
            "key".to_owned(),
            Value::String(format!("{owner}:{request_id}")),
        ),
        ("user_id".to_owned(), Value::from(owner)),
        ("value".to_owned(), audit_record),
    ]);
    let (audit_put, cmd_id) = progress_revive_audit_command_id(owner, request_id, audit_put);
    let _ = routes.command("record.put", audit_put, Some(cmd_id)).await;

    routes.notify_conv_changed(owner, &binding.conversation_id, None, false);
    routes.notify_project_push(
        owner,
        &req.project,
        &json!({
            "type": "project_brain_changed",
            "projectSequence": now_ms,
            "projectKey": req.project,
            "kind": "coordinator_progress",
            "conversationId": binding.conversation_id,
        }),
    );

    routes.notify_attention_changed(owner, "coordinator_progress");
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "woke": true,
            "disposition": "woken",
            "conversationId": binding.conversation_id,
            "projectPath": req.project,
            "wakeKey": wake_key,
            "targetedCount": targets.len(),
            "counts": counts_json,
            "targetedTitles": targeted_titles,
        }),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::project_dispatch_service::DispatchEffectPort;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    use tofu_project::dag_pump::{AbortWorkerCommand, SpawnWorkerCommand};

    struct MockReviveStore {
        records: Mutex<HashMap<(String, String), (Value, u64)>>,
        conversations: Mutex<HashMap<String, Value>>,
        active_jobs: Mutex<Vec<Value>>,
    }

    impl MockReviveStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                conversations: Mutex::new(HashMap::new()),
                active_jobs: Mutex::new(Vec::new()),
            }
        }

        fn put(&self, ns: &str, key: &str, val: Value, ver: u64) {
            self.records
                .lock()
                .unwrap()
                .insert((ns.to_owned(), key.to_owned()), (val, ver));
        }

        fn insert_conv(&self, cid: &str, proj: &str) {
            self.conversations.lock().unwrap().insert(
                cid.to_owned(),
                json!({"id": cid, "settings": {"projectPath": proj}}),
            );
        }
    }

    impl ApiStoragePort for MockReviveStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or("");
                    let key = payload["key"].as_str().unwrap_or("");
                    let guard = self.records.lock().unwrap();
                    match guard.get(&(ns.to_owned(), key.to_owned())) {
                        Some((val, ver)) => Ok(json!({"key": key, "value": val, "version": ver})),
                        None => Ok(Value::Null),
                    }
                }
                "record.list" => {
                    let ns = payload["namespace"].as_str().unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let guard = self.records.lock().unwrap();
                    let mut rows: Vec<(String, Value, u64)> = guard
                        .iter()
                        .filter(|((rns, rkey), _)| rns == ns && rkey.starts_with(prefix))
                        .map(|((_, rkey), (val, ver))| (rkey.clone(), val.clone(), *ver))
                        .collect();
                    rows.sort_by(|a, b| a.0.cmp(&b.0));
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|(k, v, ver)| json!({"key": k, "value": v, "version": ver}))
                            .collect(),
                    ))
                }
                "conversation.get" => {
                    let cid = payload["conv_id"].as_str().unwrap_or("");
                    Ok(self
                        .conversations
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "worker_job.active.list" => {
                    Ok(Value::Array(self.active_jobs.lock().unwrap().clone()))
                }
                "project.dispatch.get" => Ok(Value::Null),
                "project.dispatch.list" => Ok(Value::Array(Vec::new())),
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected query {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let val = payload["value"].clone();
                    let mut guard = self.records.lock().unwrap();
                    let next_ver = guard
                        .get(&(ns.clone(), key.clone()))
                        .map_or(1, |(_, v)| v + 1);
                    guard.insert((ns, key), (val, next_ver));
                    Ok(json!({"version": next_ver}))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected command {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }
    }

    struct RecordingWakePort {
        wakes: Mutex<Vec<(i64, String, String, String, String)>>,
    }

    impl RecordingWakePort {
        fn new() -> Self {
            Self {
                wakes: Mutex::new(Vec::new()),
            }
        }
    }

    impl DispatchEffectPort for RecordingWakePort {
        fn wake_coordinator(
            &self,
            owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<crate::project_dispatch_service::CoordinatorWakeOutcome, String> {
            self.wakes.lock().unwrap().push((
                owner,
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(crate::project_dispatch_service::CoordinatorWakeOutcome::Dispatched)
        }

        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            _command: &AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _command: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn owner_principal(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "test-key".to_owned(),
            name: "owner".to_owned(),
            scopes: scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: "owner-acct".to_owned(),
            tenant_id: Some("tenant-1".to_owned()),
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    #[tokio::test]
    async fn progress_revive_enforces_authz_wakes_with_structured_directive_and_writes_audit() {
        let owner = 99i64;
        let store = Arc::new(MockReviveStore::new());
        let wake_port = Arc::new(RecordingWakePort::new());
        let project = normalize_project_path("/repo/revive-test");
        let (_, bkey) = coordination_identity(owner, &project).ok().expect("id");
        store.insert_conv("coord-r1", &project);
        store.put(
            COORDINATION_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": project,
                "conversationId": "coord-r1",
                "availability": "available",
            }),
            1,
        );
        // Seed one real active open question (`hg_real_1`), NOT `paper3_wording`.
        store.put(
            crate::routes::router::QUESTIONS_NAMESPACE,
            &format!("{owner}:hg_real_1"),
            json!({
                "owner": owner,
                "coordinatorId": "coord-r1",
                "guidanceId": "hg_real_1",
                "turnId": "turn-q1",
                "ordinal": 3,
                "blocking": true,
                "question": "Approve release?",
                "status": "open",
                "createdAt": 1000,
            }),
            1,
        );
        let scope = json!({
            "owner": owner,
            "projectPath": project,
            "coordinatorId": "coord-r1",
            "bindingRevision": 1,
        });
        let board = json!({
            "summary": "Mixed pending board",
            "revision": 3,
            "updatedAt": 1_750_000_000_000i64,
            "tasks": [
                {
                    "title": "Ready task",
                    "status": "pending",
                    "blocker": {"kind": "next_action", "action": "run eval suite"}
                },
                {
                    "title": "Dangling decision task",
                    "status": "pending",
                    "blocker": {"kind": "needs_owner_decision", "questionId": "paper3_wording", "question": "Wording?"}
                },
                {
                    "title": "Live owner decision task",
                    "status": "pending",
                    "blocker": {"kind": "needs_owner_decision", "questionId": "hg_real_1", "question": "Approve release?"}
                },
                {
                    "title": "Pending zombie dispatch",
                    "status": "pending",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-zombie-9"}
                },
                {
                    "title": "Actionable GPU wait",
                    "status": "pending",
                    "blocker": {"kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi", "ownerAction": "Wait for free GPU"}
                },
                {
                    "title": "Terminal limit row",
                    "status": "pending",
                    "blocker": {"kind": "needs_external_resource", "resource": "Offline cluster", "check": "sinfo", "unavailable": true, "limit": "unverified"}
                }
            ]
        });
        let keys: Vec<String> = (0..6).map(|i| format!("{:032x}", i + 1)).collect();
        let head_key = canonical_head_key(owner as u64, &project);
        store.put(
            PROGRESS_HEAD_NAMESPACE,
            &head_key,
            json!({"scope": scope, "board": board, "taskKeys": keys}),
            1,
        );

        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_dispatch_effects(Arc::clone(&wake_port) as Arc<dyn DispatchEffectPort>);
        let route_path = "/api/v4/project/coordination/progress/revive";
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        // 1. Default-deny authz: unauthenticated -> 401; wrong scope -> 403.
        let body = serde_json::to_vec(&json!({"path": project})).unwrap();
        let (st, _) = read_json(
            handle_coordination_progress_revive(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                None,
                "rev-unauth",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let bad_scope = owner_principal(owner, &["read:only"]);
        let (st, _) = read_json(
            handle_coordination_progress_revive(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&bad_scope),
                "rev-forbid",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let auth = owner_principal(owner, &["conversations"]);

        // 2. Full revive targets the 4 revivable rows (ready, dangling, orphaned, external)
        //    and excludes the live owner decision + terminal limit!
        let (st, res) = read_json(
            handle_coordination_progress_revive(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&auth),
                "rev-1",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "revive failed: {res}");
        let data = &res["data"];
        assert_eq!(data["woke"], json!(true));
        assert_eq!(data["disposition"], json!("woken"));
        assert_eq!(data["targetedCount"], json!(4));
        assert_eq!(
            data["counts"],
            json!({
                "readyToDispatch": 1,
                "danglingDecision": 1,
                "orphanedDispatch": 1,
                "externalResource": 1,
                "ownerAction": 0,
            })
        );
        {
            let wakes = wake_port.wakes.lock().unwrap();
            assert_eq!(wakes.len(), 1);
            assert_eq!(wakes[0].0, owner);
            assert_eq!(wakes[0].2, "coord-r1");
            let brief = &wakes[0].4;
            assert!(brief.contains("Ready task"));
            assert!(brief.contains("Dangling decision task") && brief.contains("paper3_wording"));
            assert!(brief.contains("Pending zombie dispatch") && brief.contains("asgn-zombie-9"));
            assert!(brief.contains("Actionable GPU wait") && brief.contains("nvidia-smi"));
            assert!(!brief.contains("Live owner decision task"));
            assert!(!brief.contains("Terminal limit row"));
        }

        // Durable audit record persisted under owner scope.
        {
            let recs = store.records.lock().unwrap();
            assert!(
                recs.contains_key(&(REVIVE_AUDIT_NAMESPACE.to_owned(), format!("{owner}:rev-1")))
            );
        }

        // 3. Running coordinator returns already_running without duplicate wake.
        store.active_jobs.lock().unwrap().push(json!({
            "task_id": "conversation-attempt:coord-live",
            "conversation_id": "coord-r1",
            "status": "running",
        }));
        let (st, res) = read_json(
            handle_coordination_progress_revive(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&auth),
                "rev-busy",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res["data"]["woke"], json!(false));
        assert_eq!(res["data"]["disposition"], json!("already_running"));
        assert_eq!(wake_port.wakes.lock().unwrap().len(), 1);
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn progress_revive_audit_command_id_is_content_addressed_and_bounded() {
        let p1 = Map::from_iter([
            ("namespace".into(), json!(REVIVE_AUDIT_NAMESPACE)),
            ("key".into(), json!("7:req-1")),
            ("user_id".into(), json!(7)),
            (
                "value".into(),
                json!({
                    "owner": 7,
                    "wokeAtMs": 1_700_000_000_000i64,
                    "counts": {"readyToDispatch": 1, "danglingDecision": 0},
                }),
            ),
        ]);
        let p2 = Map::from_iter([
            (
                "value".into(),
                json!({
                    "counts": {"danglingDecision": 0, "readyToDispatch": 1},
                    "wokeAtMs": 1_700_000_000_000i64,
                    "owner": 7,
                }),
            ),
            ("user_id".into(), json!(7)),
            ("key".into(), json!("7:req-1")),
            ("namespace".into(), json!(REVIVE_AUDIT_NAMESPACE)),
        ]);
        let mut p_diff = p1.clone();
        p_diff["value"]["wokeAtMs"] = json!(1_700_000_000_001i64);

        let (ret, id1) = progress_revive_audit_command_id(7, "req-1", p1.clone());
        let (_, id2) = progress_revive_audit_command_id(7, "req-1", p2);
        let (_, id_diff) = progress_revive_audit_command_id(7, "req-1", p_diff.clone());
        let (_, id_req) = progress_revive_audit_command_id(7, "req-2", p1.clone());
        let (_, id_owner) = progress_revive_audit_command_id(8, "req-1", p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(id1, id2);
        let suffix = id1.strip_prefix("progress-revive-audit:req-1:").unwrap();
        assert!(is_lower_hex_of_len(suffix, 16));
        assert_ne!(id1, id_diff);
        assert_ne!(id1, id_req);
        assert_ne!(id1, id_owner);

        // Exact 200 vs 201 byte boundary.
        let exact_req = "r".repeat(161);
        let (_, at_200) = progress_revive_audit_command_id(7, &exact_req, p1.clone());
        assert_eq!(at_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_200.starts_with(&format!("progress-revive-audit:{exact_req}:")));
        let over_req = "r".repeat(162);
        let (_, at_201) = progress_revive_audit_command_id(7, &over_req, p1.clone());
        assert!(at_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let rest_201 = at_201.strip_prefix("progress-revive-audit:7:").unwrap();
        let (req_hex_201, body_hex_201) = rest_201.split_once(':').unwrap();
        assert_eq!(req_hex_201, sha256_hex(over_req.as_bytes()));
        assert!(is_lower_hex_of_len(body_hex_201, 64));

        for bad_req in [
            "r".repeat(250),
            "请".repeat(100),
            "req\0bad".to_owned(),
            "req\rbad".to_owned(),
            "req\nbad".to_owned(),
            "req\x7fbad".to_owned(),
        ] {
            let (_, fb1) = progress_revive_audit_command_id(7, &bad_req, p1.clone());
            let (_, fb2) = progress_revive_audit_command_id(7, &bad_req, p1.clone());
            let (_, fb_other_req) =
                progress_revive_audit_command_id(7, &format!("{bad_req}x"), p1.clone());
            let (_, fb_diff) = progress_revive_audit_command_id(7, &bad_req, p_diff.clone());
            assert_eq!(fb1, fb2);
            assert_ne!(fb1, fb_other_req);
            assert_ne!(fb1, fb_diff);
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let rest = fb1.strip_prefix("progress-revive-audit:7:").unwrap();
            let (req_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(req_hex, sha256_hex(bad_req.as_bytes()));
            assert!(is_lower_hex_of_len(body_hex, 64));
        }

        let (_, fb_extreme) = progress_revive_audit_command_id(i64::MIN, &"r".repeat(250), p1);
        assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb_extreme.bytes().any(|b| b.is_ascii_control()));
    }
}
