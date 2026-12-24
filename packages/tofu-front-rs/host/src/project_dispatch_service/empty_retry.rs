//! Consume `auto_retry_requested` from a failed empty Worker settlement and
//! restart the same assignment at most once on a different available route.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{DispatchEffectPort, DispatchError};
use crate::routes::NativeRoutes;

const WORKER_ASSIGNMENT_NAMESPACE: &str = tofu_contracts::worker_assignment::NAMESPACE;
const LEGACY_ASSIGNMENT_KEY_PREFIX: &str = "asgn-";
const DELEGATED_WORKER_SCOPE_KEY: &str = "_delegatedWorkerScope";
const EMPTY_SETTLEMENT_CODE: &str = "worker_empty_settlement";
const NO_ROUTE_CODE: &str = "auto_retry_no_route";
const DISPATCH_FAILED_CODE: &str = "auto_retry_dispatch_failed";

fn str_field<'a>(doc: &'a Value, key: &str) -> &'a str {
    doc.get(key).and_then(Value::as_str).unwrap_or("")
}

fn retry_count(doc: &Value) -> u64 {
    doc.get("auto_retry_decision")
        .and_then(|d| d.get("retry_count"))
        .and_then(Value::as_u64)
        .or_else(|| doc.get("auto_retry_count").and_then(Value::as_u64))
        .unwrap_or(0)
}

struct RetryRoute {
    model: String,
    work_class: Option<String>,
    runtime: Option<String>,
    priority: u8,
}

fn retry_candidates(doc: &Value) -> Vec<RetryRoute> {
    let current_model = str_field(doc, "model").trim().to_owned();
    let current_wc = str_field(doc, "work_class").trim().to_ascii_lowercase();
    let mut out: Vec<RetryRoute> = Vec::new();
    let mut push = |model: &str, wc: Option<&str>, runtime: Option<&str>| {
        let model = model.trim();
        if model.is_empty() || model == "default" {
            return;
        }
        let wc = wc
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let runtime = runtime
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let differs = !model.eq_ignore_ascii_case(&current_model)
            || wc.as_deref().is_some_and(|w| w != current_wc.as_str());
        if !differs {
            return;
        }
        if out.iter().any(|r| r.model == model && r.work_class == wc) {
            return;
        }
        let preferred = wc.as_deref() == Some("deep_reasoning")
            || runtime
                .as_deref()
                .is_some_and(|r| r == "native_owner_route" || r == "tofu");
        out.push(RetryRoute {
            model: model.to_owned(),
            work_class: wc,
            runtime,
            priority: u8::from(!preferred),
        });
    };
    if let Some(arr) = doc.get("route_candidates").and_then(Value::as_array) {
        for item in arr {
            if let Some(model) = item.as_str() {
                push(model, None, None);
            } else if item.is_object() {
                let model = item
                    .get("model")
                    .or_else(|| item.get("worker_model"))
                    .or_else(|| item.get("model_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                push(
                    model,
                    item.get("work_class").and_then(Value::as_str),
                    item.get("runtime")
                        .or_else(|| item.get("source"))
                        .and_then(Value::as_str),
                );
            }
        }
    }
    if let Some(model) = doc
        .get("fallback_model")
        .or_else(|| doc.get("native_fallback_model"))
        .and_then(Value::as_str)
    {
        push(model, Some("deep_reasoning"), Some("native_owner_route"));
    }
    out.sort_by_key(|r| r.priority);
    out
}

fn retry_prompt(doc: &Value, aid: &str, from: &str, to: &str, wc: &str) -> String {
    let objective = doc
        .get("objective")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| doc.get("title").and_then(Value::as_str).unwrap_or(aid));
    format!(
        "# Auto-retry after empty Worker settlement ({aid})\n\n\
         The previous attempt settled with an empty final answer and zero commit/diff \
         (`{EMPTY_SETTLEMENT_CODE}`). Retry the same assignment now.\n\
         Route: `{from}` -> `{to}` (work_class `{wc}`).\n\n## Objective\n{objective}"
    )
}

fn retry_config(doc: &Value, aid: &str, model: &str, wc: &str) -> Map<String, Value> {
    let project_path = str_field(doc, "project_path");
    let workspace = {
        let ws = str_field(doc, "workspace");
        if ws.is_empty() {
            project_path
        } else {
            ws
        }
    };
    let read_only = doc
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("workClass".into(), json!(wc));
    cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    cfg.insert("projectPath".into(), json!(workspace));
    cfg.insert("workspace".into(), json!(workspace));
    cfg.insert("canonicalProjectPath".into(), json!(project_path));
    cfg.insert("codeExecEnabled".into(), json!(!read_only));
    cfg.insert("workerReadOnly".into(), json!(read_only));
    cfg.insert(
        DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "owner": doc.get("owner").cloned().unwrap_or(json!(0)),
            "assignmentId": aid,
            "parentConversationId": str_field(doc, "parent_conversation_id"),
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc.get("branch").cloned().unwrap_or(Value::Null),
            "baseCommit": doc.get("base_commit").cloned().unwrap_or(Value::Null),
            "title": doc.get("title").cloned().unwrap_or(json!(aid)),
            "readOnly": read_only,
        }),
    );
    cfg
}

async fn list_owned_assignments(
    routes: &NativeRoutes,
    user_id: i64,
) -> Vec<(String, Value, Option<u64>)> {
    const PAGE: usize = 1000;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let prefixed = format!("{user_id}:");
    for prefix in [prefixed.as_str(), LEGACY_ASSIGNMENT_KEY_PREFIX] {
        let mut after_key: Option<String> = None;
        loop {
            let mut q = Map::new();
            q.insert("namespace".into(), json!(WORKER_ASSIGNMENT_NAMESPACE));
            q.insert("user_id".into(), json!(user_id));
            q.insert("prefix".into(), json!(prefix));
            q.insert("limit".into(), json!(PAGE));
            if let Some(cursor) = after_key.as_deref() {
                q.insert("after_key".into(), json!(cursor));
            }
            let Ok(raw) = routes.query("record.list", q).await else {
                break;
            };
            let rows = match raw {
                Value::Array(items) => items,
                Value::Object(obj) => obj
                    .get("records")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|r| r.get("key"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            for row in rows {
                let key = str_field(&row, "key").to_owned();
                let val = row["value"].clone();
                if !val.is_object() {
                    continue;
                }
                if prefix == LEGACY_ASSIGNMENT_KEY_PREFIX {
                    if let Some(owner) = val.get("owner").and_then(Value::as_u64) {
                        if owner != user_id as u64 {
                            continue;
                        }
                    }
                }
                let aid = val
                    .get("assignment_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&key)
                    .to_owned();
                if seen.insert(aid) {
                    out.push((key, val, row.get("version").and_then(Value::as_u64)));
                }
            }
            if count < PAGE {
                break;
            }
            match last_key {
                Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
                _ => break,
            }
        }
    }
    out
}

async fn put_assignment(
    routes: &NativeRoutes,
    owner: i64,
    key: &str,
    doc: Value,
    version: Option<u64>,
    command_id: &str,
) -> Result<(), DispatchError> {
    routes
        .command(
            "record.put",
            Map::from_iter([
                ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                ("user_id".to_owned(), json!(owner)),
                ("key".to_owned(), json!(key)),
                ("value".to_owned(), doc),
                ("expected_version".to_owned(), json!(version)),
            ]),
            Some(command_id.to_owned()),
        )
        .await
        .map(|_| ())
        .map_err(DispatchError::from)
}

async fn notify_parent_once(
    port: &Arc<dyn DispatchEffectPort>,
    owner: i64,
    project_path: &str,
    parent_conv: &str,
    key: &str,
    brief: &str,
) {
    let _ = crate::spawn_blocking({
        let port = Arc::clone(port);
        let project_path = project_path.to_owned();
        let parent_conv = parent_conv.to_owned();
        let key = key.to_owned();
        let brief = brief.to_owned();
        move || port.wake_coordinator(owner, &project_path, &parent_conv, &key, &brief)
    })
    .await;
}

async fn fail_without_route(
    routes: &NativeRoutes,
    port: &Arc<dyn DispatchEffectPort>,
    user_id: i64,
    key: &str,
    assignment: &Value,
    version: Option<u64>,
    assignment_id: &str,
    attempt: &str,
    count: u64,
    from_model: &str,
    from_wc: &str,
    reason: &str,
    code: &str,
    now_ms: i64,
) -> Result<(), DispatchError> {
    let mut updated = assignment.clone();
    updated["status"] = json!("failed");
    updated["error_detail"] = json!(code);
    updated["auto_retry_requested"] = json!(false);
    let route_decision = json!({
        "action": reason,
        "from_model": from_model,
        "from_work_class": from_wc,
        "route": "native_owner_route",
        "reason": reason,
        "retry_count": count,
    });
    updated["auto_retry_decision"] = json!({
        "eligible": false,
        "reason": reason,
        "retry_count": count,
        "action": reason,
        "route_decision": route_decision.clone(),
    });
    updated["route_decision"] = route_decision;
    updated["parent_notified"] = json!(false);
    updated["updated_at_ms"] = json!(now_ms);
    let cmd = format!("worker-auto-retry-{reason}:{assignment_id}:{attempt}");
    put_assignment(routes, user_id, key, updated, version, &cmd).await?;
    let brief = format!(
        "[Worker Auto-Retry Unavailable]\nAssignment: {assignment_id}\nAttempt: {attempt}\n\
         Status: failed (`{code}`)\nReason: {reason}\n\
         Current route: {from_model} (`{from_wc}`) already settled empty; no distinct \
         admitted route candidate remains. The assignment stays explicitly failed."
    );
    let parent_conv = str_field(assignment, "parent_conversation_id");
    let project_path = str_field(assignment, "project_path");
    notify_parent_once(port, user_id, project_path, parent_conv, &cmd, &brief).await;
    Ok(())
}

/// Perform at most one automatic retry for failed
/// `worker_empty_settlement` assignments that still request retry.
pub(crate) async fn sweep_empty_settled_worker_retries(
    routes: &NativeRoutes,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_ms: i64,
) -> Result<usize, DispatchError> {
    let assignments = list_owned_assignments(routes, user_id).await;
    if assignments.is_empty() {
        return Ok(0);
    }
    let mut performed = 0usize;
    for (key, assignment, version) in assignments {
        if str_field(&assignment, "status") != "failed"
            || str_field(&assignment, "error_detail") != EMPTY_SETTLEMENT_CODE
            || assignment
                .get("auto_retry_requested")
                .and_then(Value::as_bool)
                != Some(true)
            || assignment.get("parent_notified").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let count = retry_count(&assignment);
        if count > 1 {
            continue;
        }
        let assignment_id = {
            let aid = str_field(&assignment, "assignment_id");
            if aid.is_empty() {
                key.clone()
            } else {
                aid.to_owned()
            }
        };
        let worker_conv = str_field(&assignment, "worker_conversation_id").to_owned();
        let parent_conv = str_field(&assignment, "parent_conversation_id").to_owned();
        if worker_conv.is_empty() || parent_conv.is_empty() {
            continue;
        }
        let attempt = {
            let settled = str_field(&assignment, "settled_attempt_id");
            if settled.is_empty() {
                "initial".to_owned()
            } else {
                settled.to_owned()
            }
        };
        let from_model = str_field(&assignment, "model").to_owned();
        let from_wc = {
            let wc = str_field(&assignment, "work_class");
            if wc.is_empty() {
                "standard_coding".to_owned()
            } else {
                wc.to_owned()
            }
        };
        let route = retry_candidates(&assignment).into_iter().next();
        let Some(route) = route else {
            fail_without_route(
                routes,
                &port,
                user_id,
                &key,
                &assignment,
                version,
                &assignment_id,
                &attempt,
                count,
                &from_model,
                &from_wc,
                "no_available_route",
                NO_ROUTE_CODE,
                now_ms,
            )
            .await?;
            performed += 1;
            continue;
        };
        let to_wc = route
            .work_class
            .clone()
            .unwrap_or_else(|| "deep_reasoning".to_owned());
        let route_name = route
            .runtime
            .clone()
            .filter(|r| r == "native_owner_route" || r == "tofu")
            .unwrap_or_else(|| "native_owner_route".to_owned());
        let route_decision = json!({
            "action": "retry_dispatched",
            "from_model": from_model,
            "to_model": route.model,
            "from_work_class": from_wc,
            "to_work_class": to_wc,
            "route": route_name,
            "reason": EMPTY_SETTLEMENT_CODE,
            "retry_count": count,
        });
        let prompt = retry_prompt(
            &assignment,
            &assignment_id,
            &from_model,
            &route.model,
            &to_wc,
        );
        let cfg = retry_config(&assignment, &assignment_id, &route.model, &to_wc);
        let digest = &crate::routes::sha256_hex(
            format!("{assignment_id}\n{attempt}\n{}", route.model).as_bytes(),
        )[..16];
        let cmd_id = format!("worker-auto-retry:{assignment_id}:{attempt}:{digest}");
        let payload = Map::from_iter([
            ("conversation_id".to_owned(), json!(worker_conv)),
            ("user_id".to_owned(), json!(user_id)),
            ("command_id".to_owned(), json!(cmd_id)),
            ("lane_id".to_owned(), json!("main")),
            ("output_actor".to_owned(), json!("assistant")),
            ("kind".to_owned(), json!("reply")),
            ("input_actor".to_owned(), json!("virtual_user")),
            ("input_kind".to_owned(), json!("input")),
            ("dispatch_worker".to_owned(), json!(true)),
            (
                "dispatch_mode".to_owned(),
                json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
            ),
            ("require_new_conversation".to_owned(), json!(false)),
            ("require_lane_idle".to_owned(), json!(false)),
            ("reject_if_human_queued".to_owned(), json!(false)),
            (
                "input_projection".to_owned(),
                json!({
                    "role": "user",
                    "content": prompt,
                    "timestamp": now_ms,
                    "_msgId": cmd_id,
                    "_isVirtualUser": true,
                    "origin": {"blockId": "origin", "initiator": "peer"},
                }),
            ),
            ("config".to_owned(), Value::Object(cfg)),
        ]);
        match routes
            .command("turn.create_pair", payload, Some(cmd_id.clone()))
            .await
        {
            Ok(res) => {
                let mut updated = assignment.clone();
                updated["status"] = json!("running");
                updated["model"] = json!(route.model);
                updated["work_class"] = json!(to_wc);
                updated["auto_retry_requested"] = json!(false);
                updated["auto_retry_count"] = json!(count);
                updated["auto_retry_decision"] = json!({
                    "eligible": false,
                    "reason": "retry_dispatched",
                    "retry_count": count,
                    "action": "retry_dispatched",
                    "route_decision": route_decision.clone(),
                });
                updated["route_decision"] = route_decision;
                updated["parent_notified"] = json!(false);
                updated["updated_at_ms"] = json!(now_ms);
                if let Some(attempt_id) = res["attempt"]["attemptId"]
                    .as_str()
                    .or_else(|| res["attempt_id"].as_str())
                    .filter(|s| !s.is_empty())
                {
                    updated["attempt_id"] = json!(attempt_id);
                    let task_id = res["attempt"]["taskId"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("conversation-attempt:{attempt_id}"));
                    updated["task_id"] = json!(task_id);
                }
                if let Some(turn_id) = res["turn"]["turnId"]
                    .as_str()
                    .or_else(|| res["turn_id"].as_str())
                    .filter(|s| !s.is_empty())
                {
                    updated["turn_id"] = json!(turn_id);
                }
                if let Some(obj) = updated.as_object_mut() {
                    for stale in [
                        "settled_attempt_id",
                        "settled_empty",
                        "error_detail",
                        "parent_notified_status",
                        "parent_notified_attempt_id",
                    ] {
                        obj.remove(stale);
                    }
                }
                let rec_cmd = format!("worker-auto-retry-rec:{assignment_id}:{attempt}:{digest}");
                put_assignment(routes, user_id, &key, updated, version, &rec_cmd).await?;
                port.wake_resident(user_id);
                performed += 1;
            }
            Err(err) if err.message.contains("command_id was reused") => {}
            Err(_) => {
                fail_without_route(
                    routes,
                    &port,
                    user_id,
                    &key,
                    &assignment,
                    version,
                    &assignment_id,
                    &attempt,
                    count,
                    &from_model,
                    &from_wc,
                    "retry_dispatch_failed",
                    DISPATCH_FAILED_CODE,
                    now_ms,
                )
                .await?;
                performed += 1;
            }
        }
    }
    Ok(performed)
}

#[cfg(test)]
mod tests {
    use super::super::{CoordinatorWakeOutcome, DispatchEffectPort};
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tofu_project::dag_pump::{AbortWorkerCommand, SpawnWorkerCommand};

    #[derive(Default)]
    struct TestStore {
        records: Mutex<std::collections::BTreeMap<(String, String), (u64, Value)>>,
        commands: Mutex<Vec<(String, Map<String, Value>, Option<String>)>>,
    }

    impl ApiStoragePort for TestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.list" {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let rows: Vec<Value> = self
                    .records
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((r_ns, r_key), _)| r_ns == ns && r_key.starts_with(prefix))
                    .map(|((_, r_key), (ver, val))| {
                        json!({"key": r_key, "version": ver, "value": val})
                    })
                    .collect();
                return Ok(Value::Array(rows));
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands.lock().unwrap().push((
                operation.to_owned(),
                payload.clone(),
                command_id.map(str::to_owned),
            ));
            if operation == "record.put" {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                let mut recs = self.records.lock().unwrap();
                let ver = recs
                    .get(&(ns.clone(), key.clone()))
                    .map_or(1, |(v, _)| v + 1);
                recs.insert(
                    (ns, key),
                    (ver, payload.get("value").cloned().unwrap_or(Value::Null)),
                );
                return Ok(json!({"ok": true, "version": ver}));
            }
            if operation == "turn.create_pair" {
                let n = self
                    .commands
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(op, _, _)| op == "turn.create_pair")
                    .count();
                let attempt_id = format!("att-retry-{n}");
                return Ok(json!({
                    "attempt": {
                        "attemptId": attempt_id,
                        "taskId": format!("conversation-attempt:{attempt_id}"),
                    },
                    "turn": {"turnId": format!("turn-retry-{n}")},
                }));
            }
            Ok(json!({"ok": true}))
        }
    }

    #[derive(Default)]
    struct RecordingPort {
        wakes: Mutex<Vec<(String, String, String, String)>>,
        resident_wakes: AtomicUsize,
    }

    impl DispatchEffectPort for RecordingPort {
        fn wake_coordinator(
            &self,
            _owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            self.wakes.lock().unwrap().push((
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn wake_resident(&self, _owner: i64) -> bool {
            self.resident_wakes.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    const NOW_MS: i64 = 1_796_900_000_000;
    const NS: &str = WORKER_ASSIGNMENT_NAMESPACE;

    fn seed(store: &Arc<TestStore>, aid: &str, model: &str, candidates: Value) -> String {
        let key = format!("9:{aid}");
        store.records.lock().unwrap().insert(
            (NS.into(), key.clone()),
            (
                1,
                json!({
                    "owner": 9,
                    "assignment_id": aid,
                    "parent_conversation_id": "ld-1",
                    "worker_conversation_id": "wk-1",
                    "project_path": "/work/demo",
                    "workspace": "/work/demo",
                    "title": "Task",
                    "objective": "finish the deliverable",
                    "status": "failed",
                    "error_detail": EMPTY_SETTLEMENT_CODE,
                    "settled_empty": true,
                    "settled_attempt_id": "att-old",
                    "model": model,
                    "work_class": "standard_coding",
                    "route_candidates": candidates,
                    "auto_retry_requested": true,
                    "parent_notified": false,
                    "auto_retry_decision": {
                        "eligible": true,
                        "reason": "empty_settlement_retry_requested",
                        "retry_count": 1,
                    },
                }),
            ),
        );
        key
    }

    fn stored(store: &TestStore, aid: &str) -> Value {
        store
            .records
            .lock()
            .unwrap()
            .get(&(NS.into(), format!("9:{aid}")))
            .map(|(_, v)| v.clone())
            .expect("assignment record")
    }

    fn turn_creates(store: &TestStore) -> Vec<Map<String, Value>> {
        store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "turn.create_pair")
            .map(|(_, p, _)| p.clone())
            .collect()
    }

    fn routes_and_port() -> (Arc<TestStore>, Arc<NativeRoutes>, Arc<RecordingPort>) {
        let store = Arc::new(TestStore::default());
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::default());
        (store, routes, port)
    }

    #[tokio::test]
    async fn first_empty_dispatches_one_auto_retry_with_new_route() {
        let (store, routes, port) = routes_and_port();
        seed(
            &store,
            "asgn-empty-1",
            "old-model",
            json!([
                {"model": "model-a", "work_class": "standard_coding"},
                {"model": "model-b", "work_class": "deep_reasoning", "runtime": "native_owner_route"}
            ]),
        );
        let n = sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let creates = turn_creates(&store);
        assert_eq!(creates.len(), 1, "exactly one retry turn must start");
        let p = &creates[0];
        assert_eq!(p["conversation_id"], json!("wk-1"));
        assert_eq!(p["config"]["model"], json!("model-b"));
        assert_eq!(p["config"]["workClass"], json!("deep_reasoning"));
        assert_eq!(
            p["config"]["_delegatedWorkerScope"]["assignmentId"],
            json!("asgn-empty-1")
        );
        assert!(
            p["input_projection"]["content"]
                .as_str()
                .unwrap_or("")
                .contains("Auto-retry after empty Worker settlement"),
            "{p:?}"
        );
        let doc = stored(&store, "asgn-empty-1");
        assert_eq!(doc["status"], json!("running"));
        assert_eq!(doc["model"], json!("model-b"));
        assert_eq!(doc["attempt_id"], json!("att-retry-1"));
        assert_eq!(doc["auto_retry_requested"], json!(false));
        assert_eq!(
            doc["auto_retry_decision"]["reason"],
            json!("retry_dispatched")
        );
        assert_eq!(doc["auto_retry_decision"]["retry_count"], json!(1));
        assert_eq!(doc["route_decision"]["action"], json!("retry_dispatched"));
        assert_eq!(doc["route_decision"]["from_model"], json!("old-model"));
        assert_eq!(doc["route_decision"]["to_model"], json!("model-b"));
        assert_eq!(
            doc["route_decision"]["to_work_class"],
            json!("deep_reasoning")
        );
        assert_eq!(doc["route_decision"]["route"], json!("native_owner_route"));
        assert!(doc.get("error_detail").is_none(), "{doc}");
        assert!(doc.get("settled_empty").is_none(), "{doc}");
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "no parent spam on retry"
        );
        assert_eq!(port.resident_wakes.load(Ordering::SeqCst), 1);
        // Second sweep must not repeat the automatic retry.
        let again = sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .unwrap();
        assert_eq!(again, 0);
        assert_eq!(turn_creates(&store).len(), 1);
    }

    #[tokio::test]
    async fn retry_success_keeps_completed_and_never_redispatches() {
        let (store, routes, port) = routes_and_port();
        seed(
            &store,
            "asgn-empty-2",
            "old-model",
            json!([{"model": "model-b", "work_class": "deep_reasoning"}]),
        );
        assert_eq!(
            sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS)
                .await
                .unwrap(),
            1
        );
        // Simulate the retried attempt settling with a real final answer.
        {
            let mut recs = store.records.lock().unwrap();
            let (ver, doc) = recs.get_mut(&(NS.into(), "9:asgn-empty-2".into())).unwrap();
            *ver += 1;
            doc["status"] = json!("completed");
            doc["final_answer"] = json!("delivered on retry route");
            doc["settled_attempt_id"] = json!("att-retry-1");
            doc["parent_notified"] = json!(true);
            doc["auto_retry_requested"] = json!(false);
            doc["auto_retry_decision"] = json!({
                "eligible": false,
                "reason": "valid_completion",
                "retry_count": 1,
            });
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("error_detail");
                obj.remove("settled_empty");
            }
        }
        for tick in [1i64, 2i64] {
            assert_eq!(
                sweep_empty_settled_worker_retries(
                    &routes,
                    9,
                    port.clone(),
                    NOW_MS + tick * 15_000
                )
                .await
                .unwrap(),
                0
            );
        }
        let doc = stored(&store, "asgn-empty-2");
        assert_eq!(doc["status"], json!("completed"));
        assert_eq!(doc["final_answer"], json!("delivered on retry route"));
        assert_eq!(turn_creates(&store).len(), 1, "no second redispatch");
        assert!(port.wakes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn second_empty_retry_stays_failed_without_duplicate_dispatch_or_notice() {
        let (store, routes, port) = routes_and_port();
        seed(
            &store,
            "asgn-empty-3",
            "old-model",
            json!([{"model": "model-b", "work_class": "deep_reasoning"}]),
        );
        assert_eq!(
            sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS)
                .await
                .unwrap(),
            1
        );
        // Simulate the retried attempt also settling empty: core writes
        // auto_retry_requested=false and notifies the parent once.
        {
            let mut recs = store.records.lock().unwrap();
            let (ver, doc) = recs.get_mut(&(NS.into(), "9:asgn-empty-3".into())).unwrap();
            *ver += 1;
            doc["status"] = json!("failed");
            doc["error_detail"] = json!(EMPTY_SETTLEMENT_CODE);
            doc["settled_empty"] = json!(true);
            doc["settled_attempt_id"] = json!("att-retry-1");
            doc["auto_retry_requested"] = json!(false);
            doc["parent_notified"] = json!(true);
            doc["parent_notified_status"] = json!("failed");
            doc["parent_notified_attempt_id"] = json!("att-retry-1");
            doc["auto_retry_decision"] = json!({
                "eligible": false,
                "reason": "retry_attempt_also_empty",
                "retry_count": 1,
            });
        }
        for tick in [1i64, 2i64] {
            assert_eq!(
                sweep_empty_settled_worker_retries(
                    &routes,
                    9,
                    port.clone(),
                    NOW_MS + tick * 15_000
                )
                .await
                .unwrap(),
                0
            );
        }
        let doc = stored(&store, "asgn-empty-3");
        assert_eq!(doc["status"], json!("failed"));
        assert_eq!(doc["error_detail"], json!(EMPTY_SETTLEMENT_CODE));
        assert_eq!(doc["auto_retry_requested"], json!(false));
        assert_eq!(turn_creates(&store).len(), 1, "no second redispatch");
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "host must not notify parent again"
        );
    }

    #[tokio::test]
    async fn no_available_route_fails_explicitly_and_notifies_once() {
        let (store, routes, port) = routes_and_port();
        seed(
            &store,
            "asgn-empty-4",
            "exhausted-model",
            json!([{"model": "exhausted-model", "work_class": "standard_coding"}]),
        );
        assert_eq!(
            sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS)
                .await
                .unwrap(),
            1
        );
        assert!(turn_creates(&store).is_empty(), "no route, no dispatch");
        let doc = stored(&store, "asgn-empty-4");
        assert_eq!(doc["status"], json!("failed"));
        assert_eq!(doc["error_detail"], json!(NO_ROUTE_CODE));
        assert_eq!(doc["auto_retry_requested"], json!(false));
        assert_eq!(
            doc["auto_retry_decision"]["reason"],
            json!("no_available_route")
        );
        assert_eq!(doc["route_decision"]["action"], json!("no_available_route"));
        assert_eq!(
            doc["route_decision"]["from_model"],
            json!("exhausted-model")
        );
        {
            let wakes = port.wakes.lock().unwrap();
            assert_eq!(wakes.len(), 1, "notify parent exactly once");
            assert_eq!(wakes[0].1, "ld-1");
            assert!(wakes[0]
                .2
                .starts_with("worker-auto-retry-no_available_route:"));
            assert!(wakes[0].3.contains(NO_ROUTE_CODE), "{}", wakes[0].3);
            assert!(wakes[0].3.contains("no_available_route"), "{}", wakes[0].3);
        }
        // Next sweep must neither redispatch nor notify again.
        assert_eq!(
            sweep_empty_settled_worker_retries(&routes, 9, port.clone(), NOW_MS + 15_000)
                .await
                .unwrap(),
            0
        );
        assert!(port.wakes.lock().unwrap().len() == 1);
        assert!(turn_creates(&store).is_empty());
    }
}
