use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, normalize_project_path, parse_query_pairs, require_owner_id, require_principal,
    resolve_realpath_lexical, sha256_hex, v4_bad_request, v4_conditional_read_response,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use futures_util::future::join_all;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

use super::PAGE_ROWS;

pub(super) const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";

pub(in crate::routes) const WORKER_ASSIGNMENT_NAMESPACE: &str = "project.worker.assignment.v1";
pub(super) const DISPATCH_CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v1";
pub(super) const DISPATCH_LEGACY_NAMESPACE: &str = "project.dispatch.v1";

pub(super) const DISPATCH_INDEX_PAGE_ROWS: usize = 64;

pub(crate) fn router_home_location(routes: &NativeRoutes, owner_id: i64) -> String {
    let home = routes.data_dir().join("router").join(owner_id.to_string());
    let resolved = resolve_realpath_lexical(&home);
    normalize_project_path(&resolved.to_string_lossy())
}

pub(in crate::routes) fn watchdog_location(routes: &NativeRoutes, owner_id: i64) -> String {
    let home = router_home_location(routes, owner_id);
    normalize_project_path(&format!("{home}/.tofu-watchdog"))
}

pub(crate) fn watchdog_home_location(routes: &NativeRoutes, owner_id: i64) -> String {
    watchdog_location(routes, owner_id)
}

/// Throwaway probe / live-e2e test conversations should never pollute Office
/// alarms or wake the Watchdog LLM.
pub(crate) fn is_ephemeral_probe_conv_id(conv_id: &str) -> bool {
    let cid = conv_id.trim();
    cid.starts_with("live-e2e-")
        || cid.starts_with("probe-")
        || cid.starts_with("ag-auto-")
        || cid.starts_with("ag-live-")
        || cid.starts_with("ag-prev-")
        || cid.starts_with("codex-live-verify-")
}

pub(crate) struct CoordinationBinding {
    pub project_path: String,
    pub conversation_id: String,
    pub revision: i64,
    pub availability: &'static str,
    pub worker_model: String,
    pub fast_worker_model: String,
    pub reviewer_model: String,
    pub worker_thinking_depth: String,
}

impl CoordinationBinding {
    pub(super) fn to_router_state(&self) -> Value {
        json!({
            "projectPath": self.project_path,
            "conversationId": self.conversation_id,
            "revision": self.revision,
            "availability": self.availability,
            "capabilities": {
                "assign": true,
                "sendMessage": true,
                "steerSubagent": true,
            },
            "workerModel": self.worker_model,
            "fastWorkerModel": self.fast_worker_model,
            "reviewerModel": self.reviewer_model,
            "workerThinkingDepth": self.worker_thinking_depth,
        })
    }

    pub(super) fn to_binding_only(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "projectPath".to_owned(),
            Value::String(self.project_path.clone()),
        );
        m.insert(
            "conversationId".to_owned(),
            Value::String(self.conversation_id.clone()),
        );
        m.insert("revision".to_owned(), Value::from(self.revision));
        m.insert(
            "availability".to_owned(),
            Value::String(self.availability.to_owned()),
        );
        m.insert(
            "capabilities".to_owned(),
            json!({"assign": true, "sendMessage": true, "steerSubagent": true}),
        );
        m
    }
}

pub(in crate::routes) fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(in crate::routes) enum BindingError {
    BadRequest(String),
    Storage(RouteStorageError),
}

pub(in crate::routes) async fn read_coordination_binding(
    routes: &NativeRoutes,
    owner_id: i64,
    raw_path: &str,
) -> Result<CoordinationBinding, BindingError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(BindingError::BadRequest(
            "path must contain 1–4096 characters".to_owned(),
        ));
    }
    let norm = normalize_project_path(trimmed);
    if norm.is_empty() {
        return Err(BindingError::BadRequest("path is required".to_owned()));
    }
    let key = format!("{owner_id}:{}", sha256_hex(norm.as_bytes()));
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_BINDING_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(BindingError::Storage)?;
    resolve_coordination_binding_row(routes, owner_id, norm, &row).await
}

pub(super) struct ParsedBindingRow {
    project_path: String,
    conversation_id: String,
    revision: i64,
}

pub(super) fn parse_coordination_binding_row(
    owner_id: i64,
    norm: String,
    row: &Value,
) -> Result<Option<ParsedBindingRow>, BindingError> {
    if row.is_null() {
        return Ok(None);
    }
    let Some(row_obj) = row.as_object() else {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding row",
            false,
            None,
            None,
        )));
    };
    let Some(val) = row_obj.get("value").and_then(Value::as_object) else {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding value",
            false,
            None,
            None,
        )));
    };
    let stored_uid = val.get("user_id").and_then(is_strict_int);
    let stored_path = val.get("projectPath").and_then(Value::as_str);
    let stored_conv = val.get("conversationId").and_then(Value::as_str);
    if stored_uid != Some(owner_id) || stored_path != Some(norm.as_str()) || stored_conv.is_none() {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Coordination binding failed ownership integrity check",
            false,
            None,
            None,
        )));
    }
    let revision = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    let conv_id = stored_conv.unwrap().to_owned();
    Ok(Some(ParsedBindingRow {
        project_path: norm,
        conversation_id: conv_id,
        revision,
    }))
}

pub(super) fn finalize_coordination_binding(
    parsed: ParsedBindingRow,
    conv: &Value,
) -> CoordinationBinding {
    let ParsedBindingRow {
        project_path: norm,
        conversation_id: conv_id,
        revision,
    } = parsed;
    if conv_id.is_empty() {
        return CoordinationBinding {
            project_path: norm,
            conversation_id: String::new(),
            revision,
            availability: "unbound",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        };
    }
    let settings_opt = conv
        .as_object()
        .and_then(|c| c.get("metadata"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object);
    let available = settings_opt.is_some_and(|s| {
        let proj = s.get("projectPath").and_then(Value::as_str).unwrap_or("");
        normalize_project_path(proj) == norm
            && !json_truthy(s.get("archived"))
            && !json_truthy(s.get("readOnly"))
    });
    if !available {
        return CoordinationBinding {
            project_path: norm,
            conversation_id: conv_id,
            revision,
            availability: "unavailable",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        };
    }
    let settings = settings_opt.unwrap();
    let get_str = |k: &str| {
        settings
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    CoordinationBinding {
        project_path: norm,
        conversation_id: conv_id,
        revision,
        availability: "available",
        worker_model: get_str("workerModel"),
        fast_worker_model: get_str("fastWorkerModel"),
        reviewer_model: get_str("reviewerModel"),
        worker_thinking_depth: get_str("workerThinkingDepth"),
    }
}

pub(super) async fn resolve_coordination_binding_row(
    routes: &NativeRoutes,
    owner_id: i64,
    norm: String,
    row: &Value,
) -> Result<CoordinationBinding, BindingError> {
    let Some(parsed) = parse_coordination_binding_row(owner_id, norm.clone(), row)? else {
        return Ok(CoordinationBinding {
            project_path: norm,
            conversation_id: String::new(),
            revision: 0,
            availability: "unbound",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        });
    };
    if parsed.conversation_id.is_empty() {
        return Ok(finalize_coordination_binding(parsed, &Value::Null));
    }

    let mut conv_payload = Map::new();
    conv_payload.insert(
        "conv_id".to_owned(),
        Value::String(parsed.conversation_id.clone()),
    );
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv = routes
        .query("conversation.get", conv_payload)
        .await
        .map_err(BindingError::Storage)?;
    Ok(finalize_coordination_binding(parsed, &conv))
}

/// Resolve a batch of validated coordination binding rows using a single
/// pipelined `conversation.get` round trip.
pub(in crate::routes) async fn resolve_coordination_binding_rows_batch(
    routes: &NativeRoutes,
    owner_id: i64,
    items: Vec<(String, &Value)>,
) -> Vec<Result<CoordinationBinding, BindingError>> {
    enum Pending {
        Ready(Result<CoordinationBinding, BindingError>),
        NeedConv(ParsedBindingRow),
    }
    let mut pending = Vec::with_capacity(items.len());
    let mut conv_payloads = Vec::new();
    for (norm, row) in items {
        match parse_coordination_binding_row(owner_id, norm.clone(), row) {
            Ok(None) => pending.push(Pending::Ready(Ok(CoordinationBinding {
                project_path: norm,
                conversation_id: String::new(),
                revision: 0,
                availability: "unbound",
                worker_model: String::new(),
                fast_worker_model: String::new(),
                reviewer_model: String::new(),
                worker_thinking_depth: String::new(),
            }))),
            Ok(Some(parsed)) if parsed.conversation_id.is_empty() => {
                pending.push(Pending::Ready(Ok(finalize_coordination_binding(
                    parsed,
                    &Value::Null,
                ))));
            }
            Ok(Some(parsed)) => {
                let mut conv_payload = Map::new();
                conv_payload.insert(
                    "conv_id".to_owned(),
                    Value::String(parsed.conversation_id.clone()),
                );
                conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
                conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
                conv_payloads.push(conv_payload);
                pending.push(Pending::NeedConv(parsed));
            }
            Err(err) => pending.push(Pending::Ready(Err(err))),
        }
    }
    let conv_res = if conv_payloads.is_empty() {
        Ok(Vec::new())
    } else {
        routes.query_many("conversation.get", conv_payloads).await
    };
    let mut conv_iter = match conv_res {
        Ok(convs) => Ok(convs.into_iter()),
        Err(err) => Err(err),
    };
    pending
        .into_iter()
        .map(|slot| match slot {
            Pending::Ready(res) => res,
            Pending::NeedConv(parsed) => match &mut conv_iter {
                Ok(iter) => {
                    let conv = iter.next().unwrap_or(Value::Null);
                    Ok(finalize_coordination_binding(parsed, &conv))
                }
                Err(err) => Err(BindingError::Storage(err.clone())),
            },
        })
        .collect()
}

pub(crate) async fn global_router_conversation_id(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Option<String> {
    let location = router_home_location(routes, owner_id);
    let binding = read_coordination_binding(routes, owner_id, &location)
        .await
        .ok()?;
    (binding.availability == "available" && !binding.conversation_id.is_empty())
        .then_some(binding.conversation_id)
}

pub(crate) async fn coordinator_report_destination(
    routes: &NativeRoutes,
    owner: i64,
    source: &Value,
) -> Option<tofu_contracts::coordinator_report::ReportScope> {
    let home = router_home_location(routes, owner);
    if source["projectPath"] == home || source["projectPath"] == watchdog_location(routes, owner) {
        return None;
    }
    let binding = read_coordination_binding(routes, owner, &home).await.ok()?;
    if binding.availability != "available" || source["coordinatorId"] == binding.conversation_id {
        return None;
    }
    Some(tofu_contracts::coordinator_report::ReportScope {
        owner: u64::try_from(owner).ok()?,
        project_path: home,
        coordinator_id: binding.conversation_id,
        binding_revision: u64::try_from(binding.revision).ok()?,
    })
}

pub(super) fn parse_unique_query(
    query: Option<&str>,
    allowed: &[&str],
    schema_name: &str,
) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for (k, v) in parse_query_pairs(query) {
        if map.contains_key(&k) {
            return Err(format!("Repeated query field: {k}"));
        }
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "Invalid router {schema_name} ({k}): Additional properties are not allowed"
            ));
        }
        map.insert(k, v);
    }
    Ok(map)
}

// ── GET /api/v4/router & GET /api/v4/router/worker-model ──────────────

pub(super) async fn project_execution_health(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
) -> Option<Value> {
    use tofu_api_contracts::generated_api_v1::{
        ConversationSyncV3TurnStatus, TypedErrorEnvelopeKind,
    };

    let identity = Map::from_iter([
        ("user_id".to_owned(), json!(owner)),
        ("conversation_id".to_owned(), json!(conversation)),
    ]);
    let page = routes
        .query("turn.timing_trace.list", identity.clone())
        .await
        .ok()?;
    let has_more = page["has_more"].as_bool()?;
    let records = page["records"].as_array()?;
    let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(records.len());
    let mut payloads: Vec<Map<String, Value>> = Vec::with_capacity(records.len());
    let mut had_malformed = false;
    for row in records {
        let Some(turn_id) = row["turn_id"].as_str() else {
            had_malformed = true;
            break;
        };
        let Some(attempt_id) = row["attempt_id"].as_str() else {
            had_malformed = true;
            break;
        };
        let mut request = identity.clone();
        request.insert("turn_id".to_owned(), json!(turn_id));
        request.insert("include_projection".to_owned(), json!(false));
        pairs.push((turn_id, attempt_id));
        payloads.push(request);
    }
    if !payloads.is_empty() {
        let turns = routes.query_many("turn.get", payloads).await.ok()?;
        for ((turn_id, attempt_id), turn) in pairs.into_iter().zip(turns) {
            if turn["turnId"].as_str() != Some(turn_id)
                || turn["conversationId"].as_str() != Some(conversation)
            {
                return None;
            }
            if turn["laneId"].as_str()? != "main"
                || turn["currentAttemptId"].as_str() != Some(attempt_id)
            {
                continue;
            }
            let status =
                serde_json::from_value::<ConversationSyncV3TurnStatus>(turn["status"].clone())
                    .ok()?;
            let cause = serde_json::from_value::<TypedErrorEnvelopeKind>(
                turn["settlement"]["cause"].clone(),
            )
            .ok();
            let authority_withdrawn = matches!(
                cause,
                Some(
                    TypedErrorEnvelopeKind::DispatchAuthorityLost
                        | TypedErrorEnvelopeKind::DispatchGrantRevoked
                )
            );
            return Some(json!({
                "state":"observed","turnId":turn_id,"status":status,"authorityWithdrawn":authority_withdrawn,
            }));
        }
    }
    if had_malformed {
        return None;
    }
    (!has_more).then(|| json!({"state":"no_bound_attempt"}))
}

pub(super) async fn coordination_binding_page(
    routes: &NativeRoutes,
    owner: i64,
    after_key: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    coordination_binding_page_with_limit(routes, owner, after_key, PAGE_ROWS + 1).await
}

pub(in crate::routes) async fn coordination_binding_page_with_limit(
    routes: &NativeRoutes,
    owner: i64,
    after_key: &str,
    limit: usize,
) -> Result<Vec<Value>, RouteStorageError> {
    let limit = limit.clamp(1, super::RECORD_LIST_PROTOCOL_MAX_PAGE);
    let prefix = format!("{owner}:");
    let query = Map::from_iter([
        ("namespace".into(), json!(COORDINATION_BINDING_NAMESPACE)),
        ("prefix".into(), json!(prefix)),
        ("after_key".into(), json!(after_key)),
        ("limit".into(), json!(limit)),
        ("user_id".into(), json!(owner)),
    ]);
    let records = routes.query("record.list", query).await?;
    let invalid_page = || {
        RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding page",
            false,
            None,
            None,
        )
    };
    let Value::Array(rows) = records else {
        return Err(invalid_page());
    };
    if rows.len() > limit {
        return Err(invalid_page());
    }
    let mut previous = after_key;
    for row in &rows {
        let key = row["key"].as_str().ok_or_else(invalid_page)?;
        if key <= previous
            || !key.starts_with(&prefix)
            || row["value"]["user_id"].as_i64() != Some(owner)
            || row["value"]["projectPath"].as_str().is_none()
        {
            return Err(invalid_page());
        }
        previous = key;
    }
    Ok(rows)
}

pub(super) async fn handle_router_projects(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(resp) => return Some(resp),
    };
    let Some(owner_id) = require_owner_id(Some(auth)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = match parse_unique_query(query, &["cursor"], "routerProjectsQuery") {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let cursor = match params.get("cursor") {
        None => "",
        Some(c) if (1..=4096).contains(&c.chars().count()) => c.as_str(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router routerProjectsQuery (cursor)",
                path,
                request_id,
            ));
        }
    };

    let prefix = format!("{owner_id}:");
    let after_key = if cursor.is_empty() {
        String::new()
    } else {
        format!("{prefix}{cursor}")
    };
    let rows = match coordination_binding_page(routes, owner_id, &after_key).await {
        Ok(rows) => rows,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let home = router_home_location(routes, owner_id);
    let watchdog = watchdog_location(routes, owner_id);
    let visible = &rows[..rows.len().min(PAGE_ROWS)];
    let mut visible_items: Vec<(String, &Value)> = Vec::new();
    for row in visible {
        let proj_path = row["value"]["projectPath"]
            .as_str()
            .expect("validated binding path");
        let norm = normalize_project_path(proj_path);
        if norm != home && norm != watchdog {
            visible_items.push((norm, row));
        }
    }
    let resolved_bindings =
        resolve_coordination_binding_rows_batch(routes, owner_id, visible_items).await;
    let mut bindings = Vec::with_capacity(resolved_bindings.len());
    for res in resolved_bindings {
        match res {
            Ok(binding) => bindings.push(binding),
            Err(BindingError::Storage(error)) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false))
            }
            Err(BindingError::BadRequest(error)) => {
                return Some(v4_bad_request(method, &error, path, request_id))
            }
        }
    }
    let projects: Vec<Value> = join_all(bindings.into_iter().map(|binding| async move {
        let norm = binding.project_path.clone();
        let is_available = binding.availability == "available";
        let (follow_up, health_opt, report_opt, progress_opt, worker_opt) = tokio::join!(
            crate::project_dispatch_service::office_project_follow_up(routes, owner_id, &norm),
            async {
                if is_available {
                    Some(
                        project_execution_health(routes, owner_id, &binding.conversation_id)
                            .await
                            .unwrap_or_else(|| json!({"state":"unknown"})),
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        crate::routes::projects::coordinator_report_summary(
                            routes, owner_id, &binding,
                        )
                        .await,
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        crate::routes::projects::coordinator_progress_summary(
                            routes, owner_id, &binding,
                        )
                        .await,
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        crate::routes::project_workspace::read_router_worker_summary(
                            routes, auth, &binding,
                        )
                        .await,
                    )
                } else {
                    None
                }
            },
        );
        let mut project = json!({
            "projectPath": binding.project_path,
            "coordinatorConversationId": binding.conversation_id,
            "bindingRevision": binding.revision,
            "availability": binding.availability,
        });
        if is_available {
            if let Some(health) = health_opt {
                project["executionHealth"] = health;
            }
            match report_opt.expect("available report summary") {
                Ok(report) => project["lastReport"] = report,
                Err(_) => {
                    project["activityError"] = json!("The Coordinator report could not be read")
                }
            }
            match progress_opt.expect("available progress summary") {
                Ok(Some(summary)) => project
                    .as_object_mut()
                    .expect("project object")
                    .extend(summary),
                Ok(None) => {}
                Err(_) => {
                    project["activityError"] = json!("The Coordinator progress could not be read")
                }
            }
            match worker_opt.expect("available worker summary") {
                Ok(summary) => project
                    .as_object_mut()
                    .expect("project object")
                    .extend(summary),
                Err(_) => {
                    project["activityError"] =
                        json!("The Coordinator Worker history could not be read")
                }
            }
        }
        match follow_up {
            Ok(state) => project["followUpState"] = state,
            Err(error) => project["activityError"] = json!(error.message()),
        }
        project
    }))
    .await;

    let next_cursor: Value = if rows.len() > PAGE_ROWS {
        rows[PAGE_ROWS - 1]
            .get("key")
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "projects": projects,
            "nextCursor": next_cursor,
        }),
        request_id,
    ))
}
