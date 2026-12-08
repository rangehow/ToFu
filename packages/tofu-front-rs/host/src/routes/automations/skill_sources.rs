//! Automation action catalog, skill-source bindings, project bindings, and presentation handlers.

use super::*;

pub(super) fn cached_actions() -> &'static Vec<Value> {
    static ACTIONS: OnceLock<Vec<Value>> = OnceLock::new();
    ACTIONS.get_or_init(|| {
        let doc: Value = serde_json::from_str(ACTIONS_CONTRACT_JSON)
            .expect("contracts/automation_actions_v1.json must be valid JSON");
        let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(items) = doc.get("actions").and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    by_id.insert(id.to_owned(), item.clone());
                }
            }
        }
        by_id.into_values().collect()
    })
}

pub(super) fn handle_actions(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": cached_actions()}),
        request_id,
    )
}

fn skill_source_cred_scope(owner_id: i64, tenant: &str) -> String {
    let domain = storage_schema()["x-skillSource"]["credentialScopeDomain"]
        .as_str()
        .expect("skill-source credential scope domain");
    tofu_knowledge_studio::skills::automation_records::credential_scope(domain, owner_id, tenant)
}

fn skill_source_cred_seal(owner_id: i64, tenant: &str, token: &str) -> String {
    let payload = json!([
        "tofu.mtskills-credential-content/v1",
        owner_id,
        tenant,
        token
    ]);
    let encoded = serde_json::to_string(&payload).unwrap_or_default();
    sha256_hex(encoded.as_bytes())
}

fn is_valid_skill_source_cred_ref(owner_id: i64, tenant: &str, reference: &str) -> bool {
    let expected_prefix = skill_source_cred_scope(owner_id, tenant);
    reference.split_once('_').is_some_and(|(p, hex32)| {
        p == expected_prefix
            && hex32.len() == 32
            && hex32
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn validate_skill_source_entity(scope: &Scope, entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    tofu_knowledge_studio::skills::automation_records::validate_owned_source_record(
        val,
        scope.owner_id,
        scope.tenant_opt.as_deref().unwrap_or_default(),
        storage_schema(),
    )
    .map_err(|_| AutoErr::integrity("Invalid owned source record"))?;
    if entity.version > SAFE_INTEGER_MAX {
        return Err(AutoErr::integrity("Invalid owned source record"));
    }
    let cred_configured = !val.get("credentialRef").is_none_or(Value::is_null);
    Ok(json!({
        "id": SKILL_SOURCE_ID,
        "revision": entity.version,
        "credentialConfigured": cred_configured,
        "environment": val["environment"],
        "active": val["active"],
        "createdAt": val["createdAt"],
        "updatedAt": val["updatedAt"],
    }))
}

async fn fetch_skill_source_binding(
    routes: &NativeRoutes,
    scope: &Scope,
) -> Result<Option<VersionedEntity>, AutoFetchErr> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(NS_SKILL_SOURCE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{}{SKILL_SOURCE_ID}", scope.prefix)),
    );
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert(
        "automation_tenant".to_owned(),
        json!(scope.tenant_opt.as_deref().unwrap_or_default()),
    );
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(AutoFetchErr::Storage)?;
    let entity = decode_entity(scope, SKILL_SOURCE_ID, &row).map_err(AutoFetchErr::Domain)?;
    if let Some(ref ent) = entity {
        validate_skill_source_entity(scope, ent).map_err(AutoFetchErr::Domain)?;
    }
    Ok(entity)
}

fn cleanup_obsolete_skill_source_stages(
    config_dir: &Path,
    owner_id: i64,
    tenant: &str,
    entity: &VersionedEntity,
) {
    let prefix = format!("skill.{}_", skill_source_cred_scope(owner_id, tenant));
    let current_name = entity
        .value
        .get("credentialRef")
        .and_then(Value::as_str)
        .map(|r| format!("skill.{r}"));
    for row in crate::routes::fernet::vault_list_entries_raw(config_dir) {
        let Some(name) = row.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !name.starts_with(&prefix) || current_name.as_deref() == Some(name) {
            continue;
        }
        let note = row.get("note").and_then(Value::as_str).unwrap_or("");
        let parts: Vec<&str> = note.split(':').collect();
        if parts.len() == 3
            && parts[0] == "as"
            && !parts[1].is_empty()
            && parts[1].bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(stage_rev) = parts[1].parse::<i64>() {
                if stage_rev < entity.version {
                    let _ = crate::routes::fernet::vault_delete_entry(config_dir, name);
                }
            }
        }
    }
}

pub(super) async fn handle_skill_source(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let entity = match fetch_skill_source_binding(routes, &scope).await {
        Ok(e) => e,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let Some(entity) = entity else {
        let data = json!({
            "id": SKILL_SOURCE_ID,
            "revision": 0,
            "environment": "prod",
            "active": false,
            "credentialConfigured": false,
        });
        return v4_conditional_read_response(method, headers, &data, request_id);
    };
    match validate_skill_source_entity(&scope, &entity) {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_skill_source_update(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    for req_scope in ["automations:read", "automations:manage", "skills:install"] {
        if !ctx.has_scope(req_scope) {
            return AutoErr::forbidden(format!("Missing required scope: {req_scope}"))
                .into_response(method, path, request_id);
        }
    }
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(_) => {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Source configuration requires an object",
            )
            .into_response(method, path, request_id);
        }
    };
    let has_cred_key = parsed.contains_key("credential");
    let token_opt: Option<&str> = if has_cred_key {
        match parsed.get("credential") {
            Some(Value::Null) => None,
            Some(Value::String(s))
                if !s.is_empty()
                    && s.len() <= 8192
                    && s.bytes().all(|b| (33..=126).contains(&b)) =>
            {
                Some(s.as_str())
            }
            _ => {
                return AutoErr::bad_request(
                    "skills_provider_configuration",
                    "Invalid skill source credential",
                )
                .into_response(method, path, request_id);
            }
        }
    } else {
        None
    };

    let allowed_keys = [
        "expectedRevision",
        "requestId",
        "environment",
        "active",
        "credential",
    ];
    let unknown_key = parsed.keys().any(|k| !allowed_keys.contains(&k.as_str()));
    let (Some(expected_rev), Some(req_id), Some(environment), Some(active)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|v| (0..=SAFE_INTEGER_MAX).contains(v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("environment")
            .and_then(Value::as_str)
            .filter(|e| matches!(*e, "prod" | "test" | "dev")),
        parsed.get("active").and_then(Value::as_bool),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid skill source configuration",
        )
        .into_response(method, path, request_id);
    };
    if unknown_key {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid skill source configuration",
        )
        .into_response(method, path, request_id);
    }

    let current = match fetch_skill_source_binding(routes, &scope).await {
        Ok(e) => e,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut reference = current
        .as_ref()
        .and_then(|e| e.value.get("credentialRef"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut seal = current
        .as_ref()
        .and_then(|e| e.value.get("credentialSeal"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if has_cred_key {
        if let Some(tok) = token_opt {
            let Ok(rand_bytes) = crate::routes::fernet::random_bytes(16) else {
                return AutoErr::bad_request(
                    "skills_provider_configuration",
                    "Credential staging is unavailable",
                )
                .into_response(method, path, request_id);
            };
            let suffix = hex::encode(rand_bytes);
            reference = Some(format!(
                "{}_{suffix}",
                skill_source_cred_scope(scope.owner_id, &tenant_str)
            ));
            seal = Some(skill_source_cred_seal(scope.owner_id, &tenant_str, tok));
        } else {
            reference = None;
            seal = None;
        }
    }

    if (reference.is_none() != seal.is_none()) || (active && reference.is_none()) {
        return AutoErr::bad_request(
            "skills_provider_configuration",
            "Invalid owned source configuration",
        )
        .into_response(method, path, request_id);
    }
    if let Some(ref r) = reference {
        if !is_valid_skill_source_cred_ref(scope.owner_id, &tenant_str, r) {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Invalid owned source configuration",
            )
            .into_response(method, path, request_id);
        }
    }

    let source_key = format!("{}{SKILL_SOURCE_ID}", scope.prefix);
    let actor = actor_subject_id(ctx, scope.owner_id);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str.clone()));
    payload.insert("source_key".to_owned(), Value::String(source_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("actor_subject_id".to_owned(), Value::String(actor));
    payload.insert(
        "environment".to_owned(),
        Value::String(environment.to_owned()),
    );
    payload.insert("active".to_owned(), Value::Bool(active));
    payload.insert(
        "credential_ref".to_owned(),
        reference.clone().map_or(Value::Null, Value::String),
    );
    payload.insert(
        "credential_seal".to_owned(),
        seal.clone().map_or(Value::Null, Value::String),
    );
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let mut digest_map = payload.clone();
    digest_map.remove("credential_ref");
    digest_map.remove("now_ms");
    let digest = sha256_hex(canonical_json_str(&Value::Object(digest_map)).as_bytes());

    if let Some(ref cur) = current {
        let cur_cmd_id = cur
            .value
            .get("command")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str);
        let cur_digest = cur
            .value
            .get("command")
            .and_then(|c| c.get("digest"))
            .and_then(Value::as_str);
        if cur.version == expected_rev + 1
            && cur_cmd_id == Some(req_id)
            && cur_digest == Some(digest.as_str())
        {
            return match validate_skill_source_entity(&scope, cur) {
                Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                Err(err) => err.into_response(method, path, request_id),
            };
        }
    }

    let config_dir = routes.config_dir();
    if let Some(cur) = current.clone() {
        let cfg = config_dir.clone();
        let owner = scope.owner_id;
        let tenant_copy = tenant_str.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_obsolete_skill_source_stages(&cfg, owner, &tenant_copy, &cur);
        })
        .await;
    }

    let staged: Option<String> = if has_cred_key && token_opt.is_some() {
        reference.as_ref().map(|r| format!("skill.{r}"))
    } else {
        None
    };
    if let (Some(ref staged_name), Some(tok)) = (&staged, token_opt) {
        let cfg = config_dir.clone();
        let name_owned = staged_name.clone();
        let tok_owned = tok.to_owned();
        let note = format!("as:{expected_rev}:{digest}");
        let stage_res = tokio::task::spawn_blocking(move || {
            crate::routes::fernet::vault_create_entry_unique(
                &cfg,
                &name_owned,
                &tok_owned,
                Some(&note),
            )
        })
        .await;
        if !matches!(stage_res, Ok(Ok(_))) {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Credential staging is unavailable",
            )
            .into_response(method, path, request_id);
        }
    }

    let accepted: VersionedEntity = match routes
        .command("automation.skills.source.update", payload, None)
        .await
    {
        Ok(row) => match decode_entity(&scope, SKILL_SOURCE_ID, &row) {
            Ok(Some(ent)) => ent,
            Ok(None) => {
                return AutoErr::integrity("Skill source acknowledgement is missing")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        },
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_conflict" | "database_invalid_payload" | "database_forbidden"
            ) =>
        {
            if let Some(staged_name) = staged {
                let cfg = config_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::routes::fernet::vault_delete_entry(&cfg, &staged_name);
                })
                .await;
            }
            if err.code == "database_conflict" {
                return AutoErr::conflict("Skill source revision or request changed")
                    .into_response(method, path, request_id);
            }
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_unavailable" | "database_timeout"
            ) =>
        {
            match fetch_skill_source_binding(routes, &scope).await {
                Ok(Some(ent))
                    if ent.version == expected_rev + 1
                        && ent
                            .value
                            .get("command")
                            .and_then(|c| c.get("id"))
                            .and_then(Value::as_str)
                            == Some(req_id)
                        && ent
                            .value
                            .get("command")
                            .and_then(|c| c.get("digest"))
                            .and_then(Value::as_str)
                            == Some(digest.as_str()) =>
                {
                    ent
                }
                _ => return v4_storage_problem(method, &err, path, request_id, false),
            }
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let view = match validate_skill_source_entity(&scope, &accepted) {
        Ok(v) => v,
        Err(err) => return err.into_response(method, path, request_id),
    };

    let accepted_ref_name = accepted
        .value
        .get("credentialRef")
        .and_then(Value::as_str)
        .map(|r| format!("skill.{r}"));
    let cfg = config_dir;
    let owner = scope.owner_id;
    let tenant_copy = tenant_str;
    let accepted_clone = accepted.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(staged_name) = staged {
            if accepted_ref_name.as_deref() != Some(staged_name.as_str()) {
                let _ = crate::routes::fernet::vault_delete_entry(&cfg, &staged_name);
            }
        }
        cleanup_obsolete_skill_source_stages(&cfg, owner, &tenant_copy, &accepted_clone);
    })
    .await;

    v4_json_response(method, StatusCode::OK, &view, request_id)
}

pub(super) async fn handle_projects(
    routes: &NativeRoutes,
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
    let (limit, after) = match parse_pagination(query, "after") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let (rows, next_cursor) = match repo_page(routes, &scope, NS_TARGET, limit, &after).await {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let mut items = Vec::with_capacity(rows.len());
    for entity in &rows {
        match validate_and_project_binding(entity) {
            Ok(v) => items.push(v),
            Err(err) => return err.into_response(method, path, request_id),
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": items, "nextCursor": next_cursor}),
        request_id,
    )
}

pub(super) async fn handle_project(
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
    // Mirrors `AutomationProjects.binding`: non-project id returns 404, not 400.
    if !is_valid_project_id(entity_id) {
        return AutoErr::not_found("Automation project does not exist")
            .into_response(method, path, request_id);
    }
    let entity = match repo_get(routes, &scope, NS_TARGET, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation project does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match validate_and_project_binding(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_presentations(
    routes: &NativeRoutes,
    conv_id: &str,
    attempt_id: &str,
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
    let (limit, after) = match parse_pagination(query, "after") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    if conv_id.is_empty() || conv_id.chars().count() > 256 {
        return AutoErr::bad_request("invalid_entity_id", "Invalid presentation conversation")
            .into_response(method, path, request_id);
    }
    if attempt_id.is_empty() || attempt_id.chars().count() > 128 {
        return AutoErr::bad_request("invalid_entity_id", "Invalid presentation attempt")
            .into_response(method, path, request_id);
    }
    if !after.is_empty() && !is_lower_hex_64(&after) {
        return AutoErr::bad_request("invalid_history_cursor", "Invalid presentation cursor")
            .into_response(method, path, request_id);
    }

    let mut att_payload = Map::new();
    att_payload.insert(
        "attempt_id".to_owned(),
        Value::String(attempt_id.to_owned()),
    );
    att_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    let attempt = match routes.query("turn.attempt.get", att_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return AutoErr::not_found("Presentation attempt does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if attempt.get("conversationId").and_then(Value::as_str) != Some(conv_id) {
        return AutoErr::not_found("Presentation attempt does not exist")
            .into_response(method, path, request_id);
    }

    let pres_prefix = format!(
        "{}{}:{}:",
        scope.prefix,
        sha256_hex(conv_id.as_bytes()),
        sha256_hex(attempt_id.as_bytes())
    );
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(NS_PRESENTATION.to_owned()),
    );
    list_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    list_payload.insert(
        "automation_tenant".to_owned(),
        json!(scope.tenant_opt.as_deref().unwrap_or_default()),
    );
    list_payload.insert("prefix".to_owned(), Value::String(pres_prefix.clone()));
    list_payload.insert("limit".to_owned(), Value::from(limit as i64));
    if !after.is_empty() {
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(format!("{pres_prefix}{after}")),
        );
    }
    let raw = match routes.query("record.list", list_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return AutoErr::integrity("Invalid presentation page")
            .into_response(method, path, request_id);
    };
    if rows.len() > limit {
        return AutoErr::integrity("Invalid presentation page")
            .into_response(method, path, request_id);
    }

    let mut result = Vec::with_capacity(rows.len());
    let mut last_cursor = String::new();
    for row in rows {
        let Some(pointer) = row.get("value").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        };
        let ptr_tenant = match pointer.get("tenantId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::integrity("Invalid owned presentation reference")
                    .into_response(method, path, request_id);
            }
        };
        let Some(ptr_id) = pointer
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| is_lower_hex_64(s))
        else {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        };
        if pointer.get("ownerId").and_then(is_strict_int) != Some(scope.owner_id)
            || ptr_tenant != scope.tenant_opt.as_deref()
            || pointer.get("conversationId").and_then(Value::as_str) != Some(conv_id)
            || pointer.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
            || row.get("key").and_then(Value::as_str)
                != Some(format!("{pres_prefix}{ptr_id}").as_str())
            || (!last_cursor.is_empty() && ptr_id <= last_cursor.as_str())
        {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        }
        last_cursor = ptr_id.to_owned();
        let Some(run_id) = pointer.get("runId").and_then(Value::as_str) else {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        };
        let Some(step_id) = pointer.get("stepId").and_then(Value::as_str) else {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        };
        let run_entity = match repo_get(routes, &scope, NS_RUN, run_id).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return AutoErr::integrity("Presentation has no matching run output")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        let step_state = run_entity
            .value
            .get("steps")
            .and_then(Value::as_object)
            .and_then(|s| s.get(step_id))
            .and_then(Value::as_object);
        let evidence = run_entity
            .value
            .get("trigger")
            .and_then(Value::as_object)
            .and_then(|t| t.get("evidence"))
            .and_then(Value::as_object);
        let step_ok = step_state.is_some_and(|st| {
            st.get("status").and_then(Value::as_str) == Some("succeeded")
                && st
                    .get("effectKey")
                    .and_then(Value::as_str)
                    .is_some_and(|ek| sha256_hex(ek.as_bytes()) == ptr_id)
        });
        let Some(ev) = evidence.filter(|ev| {
            ["attemptId", "turnId", "conversationId"]
                .iter()
                .all(|k| ev.get(*k) == pointer.get(*k))
        }) else {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        };
        if !step_ok {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        }
        // Validate target against attempt (mirrors presentation_index.validate_target).
        let target_ok = ev.get("conversationId") == attempt.get("conversationId")
            && ev.get("attemptId") == attempt.get("attemptId")
            && ev.get("turnId") == attempt.get("turnId");
        if !target_ok {
            return AutoErr::integrity("Presentation target does not match attempt")
                .into_response(method, path, request_id);
        }
        let mut item = Map::new();
        for (k, v) in pointer {
            if k != "ownerId" && k != "tenantId" {
                item.insert(k.clone(), v.clone());
            }
        }
        item.insert(
            "output".to_owned(),
            step_state
                .and_then(|st| st.get("output"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        result.push(Value::Object(item));
    }

    let next_cursor = if rows.len() == limit {
        last_cursor
    } else {
        String::new()
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": result, "nextCursor": next_cursor}),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_project_update(
    routes: &NativeRoutes,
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
    let (ctx, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedRevision", "requestId", "root", "label", "active"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(expected_rev), Some(req_id), Some(raw_root), Some(label), Some(active)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|v| (0..=SAFE_INTEGER_MAX).contains(v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("root")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_ROOT_MAX_CHARS),
        parsed
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_LABEL_MAX_CHARS),
        parsed.get("active").and_then(Value::as_bool),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation ProjectUpdateRequest",
        )
        .into_response(method, path, request_id);
    };

    let raw_root_owned = raw_root.to_owned();
    let root = match tokio::task::spawn_blocking(move || {
        canonical_project_root(&raw_root_owned, active, active)
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => return err.into_response(method, path, request_id),
        Err(_) => {
            return AutoErr::bad_request("invalid_project_root", "Project root is unavailable")
                .into_response(method, path, request_id)
        }
    };
    let identity = format!("project_{}", sha256_hex(root.as_bytes()));
    let project_key = format!("{}{identity}", scope.prefix);
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("project_key".to_owned(), Value::String(project_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("root".to_owned(), Value::String(root));
    payload.insert("label".to_owned(), Value::String(label.to_owned()));
    payload.insert("active".to_owned(), Value::Bool(active));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let row = match routes
        .command("automation.project.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let saved = match decode_entity(&scope, &identity, &row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid project binding")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match validate_and_project_binding(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}
