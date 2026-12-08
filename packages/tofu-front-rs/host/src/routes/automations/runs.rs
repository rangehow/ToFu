//! Automation run read, start, approve, and cancel handlers.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_definition_runs(
    routes: &NativeRoutes,
    definition_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (limit, before) = match parse_pagination(query, "before") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    // Verify owned definition exists first (mirrors AutomationManagement.history).
    match repo_get(routes, &scope, NS_DEFINITION, definition_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    }
    if !before.is_empty() && !is_valid_history_cursor(&before) {
        return AutoErr::bad_request(
            "invalid_history_cursor",
            "Invalid automation history cursor",
        )
        .into_response(method, path, request_id);
    }
    let hist_prefix = format!("{}{definition_id}:", scope.prefix);
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(NS_HISTORY.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(hist_prefix.clone()));
    payload.insert(
        "before_key".to_owned(),
        Value::String(format!(
            "{hist_prefix}{}",
            if before.is_empty() { "~" } else { &before }
        )),
    );
    payload.insert("limit".to_owned(), Value::from(limit as i64));
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert(
        "automation_tenant".to_owned(),
        json!(scope.tenant_opt.as_deref().unwrap_or_default()),
    );
    let raw = match routes.query("record.list", payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return AutoErr::integrity("Invalid automation history page")
            .into_response(method, path, request_id);
    };
    if rows.len() > limit {
        return AutoErr::integrity("Invalid automation history page")
            .into_response(method, path, request_id);
    }

    let mut views = Vec::with_capacity(rows.len());
    let mut prev_cursor: Option<String> = None;
    for row in rows {
        let Some(pointer) = row.get("value").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid owned history pointer")
                .into_response(method, path, request_id);
        };
        let ptr_tenant = match pointer.get("tenantId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::integrity("Invalid owned history pointer")
                    .into_response(method, path, request_id);
            }
        };
        let ptr_created = pointer
            .get("createdAt")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let ptr_id = pointer.get("id").and_then(Value::as_str);
        let (Some(ptr_created_val), Some(ptr_id_str)) = (ptr_created, ptr_id) else {
            return AutoErr::integrity("Invalid owned history pointer")
                .into_response(method, path, request_id);
        };
        if pointer.get("definitionId").and_then(Value::as_str) != Some(definition_id)
            || pointer.get("ownerId").and_then(is_strict_int) != Some(scope.owner_id)
            || ptr_tenant != scope.tenant_opt.as_deref()
        {
            return AutoErr::integrity("Invalid owned history pointer")
                .into_response(method, path, request_id);
        }
        let run_entity = match repo_get(routes, &scope, NS_RUN, ptr_id_str).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return AutoErr::integrity("History has no matching run")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        let run_created = run_entity.value.get("createdAt").and_then(Value::as_f64);
        if run_entity.value.get("definitionId").and_then(Value::as_str) != Some(definition_id)
            || run_created != Some(ptr_created_val)
        {
            return AutoErr::integrity("History has no matching run")
                .into_response(method, path, request_id);
        }
        let cursor = format!(
            "{:016}:{}",
            (ptr_created_val * 1000.0) as i64,
            run_entity.id
        );
        if row.get("key").and_then(Value::as_str) != Some(format!("{hist_prefix}{cursor}").as_str())
        {
            return AutoErr::integrity("Invalid history index key")
                .into_response(method, path, request_id);
        }
        if let Some(ref prev) = prev_cursor {
            if cursor >= *prev {
                return AutoErr::integrity("Invalid history ordering")
                    .into_response(method, path, request_id);
            }
        }
        prev_cursor = Some(cursor);
        match run_view(&run_entity) {
            Ok(v) => views.push(v),
            Err(err) => return err.into_response(method, path, request_id),
        }
    }
    let next_cursor = if views.len() == limit {
        prev_cursor.unwrap_or_default()
    } else {
        String::new()
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": views, "nextCursor": next_cursor}),
        request_id,
    )
}

pub(super) async fn handle_run(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let entity = match repo_get(routes, &scope, NS_RUN, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match run_view(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_run_cancel(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    let (_, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["requestId", "reason"])) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(req_id), Some(reason)) = (
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 1000),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation CancelRequest",
        )
        .into_response(method, path, request_id);
    };
    if !is_valid_entity_id(entity_id) {
        return AutoErr::bad_request("invalid_entity_id", "Invalid automation entity id")
            .into_response(method, path, request_id);
    }

    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert(
        "run_key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
    );
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let res = match routes.command("automation.run.cancel", payload, None).await {
        Ok(val) => val,
        Err(err) if err.code == "database_not_found" => {
            return AutoErr::not_found("Automation run does not exist")
                .into_response(method, path, request_id)
        }
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(run_row) = res.get("run") else {
        return AutoErr::integrity("Invalid automation record envelope")
            .into_response(method, path, request_id);
    };
    let saved = match decode_entity(&scope, entity_id, run_row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match run_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

const RUN_CONTRACT: &str = "tofu.automation-run/v1";

fn require_execute_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read") || !ctx.has_scope("automations:execute") {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn require_approve_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read")
        || !ctx.has_scope("automations:manage")
        || !ctx.has_scope("automations:execute")
    {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn occurrence_id(definition_id: &str, event_kind: &str, event_id: &str) -> String {
    let payload = json!({
        "definitionId": definition_id,
        "eventKind": event_kind,
        "eventId": event_id,
    });
    format!("ar_{}", sha256_hex(canonical_json_str(&payload).as_bytes()))
}

fn is_valid_str_len(v: Option<&Value>, min: usize, max: usize) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| (min..=max).contains(&s.chars().count()))
}

pub(super) fn validate_builtin_action_args(
    action_id: &str,
    args: &Map<String, Value>,
) -> Option<bool> {
    let only_keys = |allowed: &[&str]| args.keys().all(|k| allowed.contains(&k.as_str()));
    match action_id {
        "project.responsibility.run" => Some(
            only_keys(&["projectPath", "responsibilityId"])
                && is_valid_str_len(args.get("projectPath"), 1, 4096)
                && is_valid_str_len(args.get("responsibilityId"), 1, 256),
        ),
        "task.show_time" => Some(
            only_keys(&["timezone"])
                && args
                    .get("timezone")
                    .is_none_or(|v| is_valid_str_len(Some(v), 1, 100)),
        ),
        "skills.check" => {
            if !only_keys(&["provider", "names", "initialize"]) {
                return Some(false);
            }
            let prov_ok = args.get("provider").and_then(Value::as_str) == Some("mtskills");
            let init_ok = matches!(
                args.get("initialize").and_then(Value::as_str),
                Some("baseline" | "process")
            );
            let names_ok = args
                .get("names")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            item.as_str()
                                .is_some_and(|s| is_valid_entity_id(s) && seen.insert(s))
                        })
                });
            Some(prov_ok && init_ok && names_ok)
        }
        "skills.activate" => {
            Some(only_keys(&["snapshotId"]) && is_valid_str_len(args.get("snapshotId"), 1, 200))
        }
        "agent.run" => {
            if !only_keys(&[
                "objective",
                "skillSnapshotId",
                "targetMcpIds",
                "conversationPolicy",
                "conversationId",
            ]) {
                return Some(false);
            }
            let obj_ok = is_valid_str_len(args.get("objective"), 1, 24_000);
            let pol_ok = matches!(
                args.get("conversationPolicy").and_then(Value::as_str),
                Some("new" | "reuse")
            );
            let snap_ok = args
                .get("skillSnapshotId")
                .is_none_or(|v| is_valid_str_len(Some(v), 1, 200));
            let conv_ok = args
                .get("conversationId")
                .is_none_or(|v| is_valid_str_len(Some(v), 1, 200));
            let mcp_ok = args.get("targetMcpIds").is_none_or(|v| {
                v.as_array().is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            item.as_str().is_some_and(|s| {
                                (1..=200).contains(&s.chars().count()) && seen.insert(s)
                            })
                        })
                })
            });
            Some(obj_ok && pol_ok && snap_ok && conv_ok && mcp_ok)
        }
        "flow.run" => Some(
            only_keys(&["definitionId", "inputs"])
                && is_valid_str_len(args.get("definitionId"), 1, 200)
                && args.get("inputs").is_some_and(Value::is_object),
        ),
        "condition.agent" => Some(
            only_keys(&["question", "evidence"])
                && is_valid_str_len(args.get("question"), 1, 8000)
                && args.get("evidence").is_some_and(Value::is_object),
        ),
        "result.verify" => {
            if !only_keys(&["checks", "resultRef"]) {
                return Some(false);
            }
            let ref_ok = is_valid_str_len(args.get("resultRef"), 1, 200);
            let checks_ok = args
                .get("checks")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            let Some(obj) = item.as_object() else {
                                return false;
                            };
                            if obj.len() != 2 {
                                return false;
                            }
                            let (Some(kind), Some(id)) = (
                                obj.get("kind").and_then(Value::as_str),
                                obj.get("id").and_then(Value::as_str),
                            ) else {
                                return false;
                            };
                            matches!(kind, "project_check" | "artifact" | "mcp_contract")
                                && (1..=200).contains(&id.chars().count())
                                && seen.insert((kind, id))
                        })
                });
            Some(ref_ok && checks_ok)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_run_start(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    let (ctx, scope) = match require_execute_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(expected_rev), Some(req_id)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| (1..=SAFE_INTEGER_MAX).contains(&v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation StartRequest",
        )
        .into_response(method, path, request_id);
    };
    if !is_valid_entity_id(entity_id) {
        return AutoErr::bad_request("invalid_entity_id", "Invalid automation entity id")
            .into_response(method, path, request_id);
    }

    let now_ms = now_millis().max(1);
    let now_secs = (now_ms as f64) / 1000.0;
    let event_id = format!("manual:{req_id}");
    let run_id = occurrence_id(entity_id, "manual", &event_id);

    for attempt in 0..2 {
        let mut event = Map::new();
        event.insert("id".to_owned(), Value::String(event_id.clone()));
        event.insert("kind".to_owned(), Value::String("manual".to_owned()));
        event.insert("occurredAt".to_owned(), json!(now_secs));
        event.insert("origin".to_owned(), Value::String("human".to_owned()));
        event.insert("evidence".to_owned(), Value::Object(Map::new()));
        event.insert("automationChain".to_owned(), Value::Array(Vec::new()));

        let existing = match repo_get(routes, &scope, NS_RUN, &run_id).await {
            Ok(e) => e,
            Err(err) => return err.into_response(method, path, request_id),
        };
        if let Some(run_entity) = existing {
            let def_rev = run_entity
                .value
                .get("definitionRevision")
                .and_then(is_strict_int);
            let frozen = run_entity.value.get("trigger").and_then(Value::as_object);
            let trigger_matches = frozen.is_some_and(|f| {
                ["id", "kind", "origin", "evidence", "automationChain"]
                    .iter()
                    .all(|k| f.get(*k) == event.get(*k))
            });
            if def_rev != Some(expected_rev) || !trigger_matches {
                return AutoErr::conflict("Manual occurrence request changed")
                    .into_response(method, path, request_id);
            }
            let job_id = run_entity
                .value
                .get("jobId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut job_payload = Map::new();
            job_payload.insert("task_id".to_owned(), Value::String(job_id.to_owned()));
            job_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
            match routes.query("worker_job.get", job_payload).await {
                Ok(Value::Null) => {
                    return AutoErr::integrity("Accepted automation has no durable job")
                        .into_response(method, path, request_id);
                }
                Ok(_) => {}
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            }
            return match run_view(&run_entity) {
                Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                Err(err) => err.into_response(method, path, request_id),
            };
        }

        let definition = match repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
            Ok(Some(d)) => d,
            Ok(None) => {
                return AutoErr::not_found("Automation resource does not exist")
                    .into_response(method, path, request_id)
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        if definition.version != expected_rev {
            return AutoErr::conflict("Automation definition revision changed")
                .into_response(method, path, request_id);
        }
        let Some(rule) = definition
            .value
            .get("definition")
            .and_then(Value::as_object)
        else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        if let Some(project_id) = rule
            .get("projectId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !is_valid_project_id(project_id) {
                return AutoErr::not_found("Automation project does not exist")
                    .into_response(method, path, request_id);
            }
            let proj = match repo_get(routes, &scope, NS_TARGET, project_id).await {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return AutoErr::not_found("Automation project does not exist")
                        .into_response(method, path, request_id)
                }
                Err(err) => return err.into_response(method, path, request_id),
            };
            if validate_and_project_binding(&proj).is_err()
                || proj.value.get("active").and_then(Value::as_bool) != Some(true)
            {
                return AutoErr::not_found("Automation project does not exist")
                    .into_response(method, path, request_id);
            }
            event.insert("projectId".to_owned(), Value::String(project_id.to_owned()));
        }

        let Some(grant) = definition
            .value
            .get("grant")
            .and_then(Value::as_object)
            .and_then(|g| g.get("principal"))
            .and_then(Value::as_object)
        else {
            return AutoErr::bad_request(
                "automation_grant_required",
                "Publish an authorized definition before running it",
            )
            .into_response(method, path, request_id);
        };
        let grant_owner = grant.get("owner_user_id").and_then(is_strict_int);
        let grant_tenant = match grant.get("tenant_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::bad_request(
                    "automation_grant_invalid",
                    "Automation execution grant is invalid",
                )
                .into_response(method, path, request_id);
            }
        };
        let grant_scopes: Vec<&str> = grant
            .get("scopes")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if grant_owner != Some(scope.owner_id)
            || grant_tenant != scope.tenant_opt.as_deref()
            || grant_scopes.contains(&"admin")
        {
            return AutoErr::bad_request(
                "automation_grant_invalid",
                "Automation execution grant is invalid",
            )
            .into_response(method, path, request_id);
        }
        for s in &grant_scopes {
            if !ctx.has_scope(s) {
                return AutoErr::forbidden(format!(
                    "principal '{}' lacks scope '{s}'",
                    actor_subject_id(ctx, scope.owner_id)
                ))
                .into_response(method, path, request_id);
            }
        }
        if definition
            .value
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return AutoErr::bad_request(
                "automation_disabled",
                "Automatic triggers require an enabled rule",
            )
            .into_response(method, path, request_id);
        }

        let Some(compiled) = definition.value.get("compiled").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let (Some(def_digest), Some(actions), Some(step_order)) = (
            compiled.get("digest").and_then(Value::as_str),
            compiled.get("actions"),
            compiled.get("stepOrder").and_then(Value::as_array),
        ) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let max_runtime_secs = rule
            .get("policy")
            .and_then(Value::as_object)
            .and_then(|p| p.get("maxRuntimeSeconds"))
            .and_then(Value::as_f64)
            .unwrap_or(300.0);
        let Some(rule_steps) = rule.get("steps").and_then(Value::as_array) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let mut steps_map = Map::new();
        for step in rule_steps {
            let Some(sid) = step.get("id").and_then(Value::as_str) else {
                return AutoErr::integrity("Invalid automation definition")
                    .into_response(method, path, request_id);
            };
            steps_map.insert(
                sid.to_owned(),
                json!({
                    "status": "pending",
                    "attempts": 0,
                    "effectKey": format!("{run_id}:{sid}"),
                }),
            );
        }
        let trigger_val = Value::Object(event);
        let trig_digest = sha256_hex(canonical_json_str(&trigger_val).as_bytes());
        let run_key = format!("{}{run_id}", scope.prefix);
        let job_id = format!("automation-run:{}", sha256_hex(run_key.as_bytes()));

        let mut new_run_obj = Map::new();
        new_run_obj.insert(
            "contract".to_owned(),
            Value::String(RUN_CONTRACT.to_owned()),
        );
        new_run_obj.insert("id".to_owned(), Value::String(run_id.clone()));
        new_run_obj.insert(
            "definitionId".to_owned(),
            Value::String(entity_id.to_owned()),
        );
        new_run_obj.insert(
            "definitionRevision".to_owned(),
            Value::from(definition.version),
        );
        new_run_obj.insert(
            "definitionDigest".to_owned(),
            Value::String(def_digest.to_owned()),
        );
        new_run_obj.insert("snapshot".to_owned(), Value::Object(rule.clone()));
        new_run_obj.insert("actions".to_owned(), actions.clone());
        new_run_obj.insert("stepOrder".to_owned(), Value::Array(step_order.clone()));
        new_run_obj.insert("trigger".to_owned(), trigger_val);
        new_run_obj.insert("triggerDigest".to_owned(), Value::String(trig_digest));
        new_run_obj.insert("automationChain".to_owned(), json!([entity_id]));
        new_run_obj.insert("status".to_owned(), Value::String("queued".to_owned()));
        new_run_obj.insert("createdAt".to_owned(), json!(now_secs));
        new_run_obj.insert("updatedAt".to_owned(), json!(now_secs));
        new_run_obj.insert("deadlineAt".to_owned(), json!(now_secs + max_runtime_secs));
        new_run_obj.insert("fence".to_owned(), Value::Null);
        new_run_obj.insert("steps".to_owned(), Value::Object(steps_map));
        new_run_obj.insert("ownerId".to_owned(), Value::from(scope.owner_id));
        new_run_obj.insert(
            "tenantId".to_owned(),
            scope
                .tenant_opt
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        new_run_obj.insert("jobId".to_owned(), Value::String(job_id));
        new_run_obj.insert("principal".to_owned(), Value::Object(grant.clone()));

        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
        payload.insert(
            "tenant_id".to_owned(),
            Value::String(scope.tenant_opt.clone().unwrap_or_default()),
        );
        payload.insert("run_key".to_owned(), Value::String(run_key));
        payload.insert("run".to_owned(), Value::Object(new_run_obj));
        payload.insert("now_ms".to_owned(), Value::from(now_ms));
        payload.insert(
            "definition_key".to_owned(),
            Value::String(format!("{}{entity_id}", scope.prefix)),
        );
        payload.insert(
            "definition_revision".to_owned(),
            Value::from(definition.version),
        );
        payload.insert(
            "definition_digest".to_owned(),
            Value::String(def_digest.to_owned()),
        );
        payload.insert("producer_fence".to_owned(), Value::Null);

        match routes.command("automation.run.admit", payload, None).await {
            Ok(res) => {
                let Some(run_row) = res.get("run") else {
                    return AutoErr::integrity("Invalid automation record envelope")
                        .into_response(method, path, request_id);
                };
                let saved = match decode_entity(&scope, &run_id, run_row) {
                    Ok(Some(e)) => e,
                    Ok(None) => {
                        return AutoErr::integrity("Invalid automation record envelope")
                            .into_response(method, path, request_id);
                    }
                    Err(err) => return err.into_response(method, path, request_id),
                };
                return match run_view(&saved) {
                    Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                    Err(err) => err.into_response(method, path, request_id),
                };
            }
            Err(err) if err.code == "database_conflict" => {
                if attempt == 0 {
                    if let Ok(Some(_)) = repo_get(routes, &scope, NS_RUN, &run_id).await {
                        continue;
                    }
                }
                return AutoErr::conflict(err.message).into_response(method, path, request_id);
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    AutoErr::conflict("Automation occurrence conflict").into_response(method, path, request_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_run_approve(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if body.len() > MAX_REQUEST_BYTES {
        return Some(v4_payload_too_large(
            method,
            MAX_REQUEST_BYTES,
            path,
            request_id,
        ));
    }
    let (ctx, scope) = match require_approve_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["stepId", "expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return Some(
                AutoErr::bad_request("invalid_management_request", detail)
                    .into_response(method, path, request_id),
            )
        }
    };
    let (Some(step_id), Some(expected_rev), Some(req_id)) = (
        parsed
            .get("stepId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s)),
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| (1..=SAFE_INTEGER_MAX).contains(&v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return Some(
            AutoErr::bad_request(
                "invalid_management_request",
                "Invalid automation ApproveRequest",
            )
            .into_response(method, path, request_id),
        );
    };
    let entity = match repo_get(routes, &scope, NS_RUN, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::not_found("Automation run does not exist")
                    .into_response(method, path, request_id),
            )
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let Some(step) = entity
        .value
        .get("snapshot")
        .and_then(Value::as_object)
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .and_then(|steps| {
            steps
                .iter()
                .find(|s| s.get("id").and_then(Value::as_str) == Some(step_id))
        })
    else {
        return Some(
            AutoErr::conflict("Approval step does not exist")
                .into_response(method, path, request_id),
        );
    };
    let Some(action_id) = step.get("action").and_then(Value::as_str) else {
        return Some(
            AutoErr::integrity("Invalid automation step action")
                .into_response(method, path, request_id),
        );
    };
    let Some(action_doc) = entity
        .value
        .get("actions")
        .and_then(Value::as_object)
        .and_then(|a| a.get(action_id))
    else {
        return Some(
            AutoErr::integrity("Invalid automation action contract")
                .into_response(method, path, request_id),
        );
    };
    if action_doc.get("id").and_then(Value::as_str) != Some(action_id)
        || validate_action_contract_doc(action_doc).is_err()
    {
        return Some(
            AutoErr::integrity("Invalid automation action contract")
                .into_response(method, path, request_id),
        );
    }
    let mut required_scopes: Vec<String> = vec![
        "automations:read".to_owned(),
        "automations:manage".to_owned(),
        "automations:execute".to_owned(),
    ];
    if let Some(arr) = action_doc.get("requiredScopes").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            if !required_scopes.iter().any(|x| x == s) {
                required_scopes.push(s.to_owned());
            }
        }
    }
    required_scopes.sort();
    for s in &required_scopes {
        if !ctx.has_scope(s) {
            return Some(
                AutoErr::forbidden(format!(
                    "principal '{}' lacks scope '{s}'",
                    actor_subject_id(ctx, scope.owner_id)
                ))
                .into_response(method, path, request_id),
            );
        }
    }
    let Some(arguments) = entity
        .value
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|s| s.get(step_id))
        .and_then(Value::as_object)
        .and_then(|st| st.get("arguments"))
        .filter(|arguments| arguments.is_object())
    else {
        return Some(
            AutoErr::conflict("Approval requires concrete review arguments")
                .into_response(method, path, request_id),
        );
    };
    if validate_action_value(&action_doc["input"], arguments, false).is_err() {
        return Some(
            AutoErr::bad_request(
                "invalid_action_arguments",
                "Invalid automation action arguments",
            )
            .into_response(method, path, request_id),
        );
    }

    let actor = json!({
        "kind": "user",
        "subject_id": actor_subject_id(ctx, scope.owner_id),
        "owner_user_id": scope.owner_id,
        "tenant_id": scope.tenant_opt,
        "scopes": required_scopes,
    });
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert(
        "run_key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
    );
    payload.insert("step_id".to_owned(), Value::String(step_id.to_owned()));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));
    payload.insert("actor_principal".to_owned(), actor);
    payload.insert(
        "arguments_json".to_owned(),
        Value::String(canonical_json_str(arguments)),
    );
    payload.insert(
        "action_json".to_owned(),
        Value::String(canonical_json_str(action_doc)),
    );

    let res = match routes
        .command("automation.run.approve", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return Some(AutoErr::conflict(err.message).into_response(method, path, request_id))
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(run_row) = res.get("run") else {
        return Some(
            AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id),
        );
    };
    let saved = match decode_entity(&scope, entity_id, run_row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::integrity("Invalid automation record envelope")
                    .into_response(method, path, request_id),
            )
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    Some(match run_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    })
}
