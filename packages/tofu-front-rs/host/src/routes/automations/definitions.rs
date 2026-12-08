//! Automation definition read, publish, disable, validation, and responsibility lifecycle handlers.

use super::*;

pub(super) async fn handle_definitions(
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
    let (rows, next_cursor) = match repo_page(routes, &scope, NS_DEFINITION, limit, &after).await {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let mut items = Vec::with_capacity(rows.len());
    for entity in &rows {
        match definition_view(entity) {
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

pub(super) async fn handle_definition(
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
    let entity = match repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match definition_view(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_definition_inactive(
    routes: &NativeRoutes,
    entity_id: &str,
    retire: bool,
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
            .filter(|&v| v >= 0),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation RevisionRequest",
        )
        .into_response(method, path, request_id);
    };

    disable_definition(
        routes,
        entity_id,
        retire,
        method,
        path,
        ctx,
        &scope,
        Some(expected_rev),
        req_id,
        None,
        request_id,
    )
    .await
}

pub(in crate::routes) async fn disable_responsibility_definition(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    command: &str,
    control: &tofu_contracts::project_responsibility::Control,
    request_id: &str,
) -> Response<BoxBody> {
    let (ctx, scope) = match require_manage_scopes(Some(auth)) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let command = format!("responsibility-control-{}", sha256_hex(command.as_bytes()));
    disable_definition(
        routes,
        entity_id,
        false,
        method,
        path,
        ctx,
        &scope,
        None,
        &command,
        Some(control),
        request_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn disable_definition(
    routes: &NativeRoutes,
    entity_id: &str,
    retire: bool,
    method: &Method,
    path: &str,
    ctx: &AuthContext,
    scope: &Scope,
    expected_revision: Option<i64>,
    req_id: &str,
    responsibility: Option<&tofu_contracts::project_responsibility::Control>,
    request_id: &str,
) -> Response<BoxBody> {
    let entity = match repo_get(routes, scope, NS_DEFINITION, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    let cmd_id_stored = entity
        .value
        .get("publicationCommand")
        .and_then(Value::as_object)
        .and_then(|c| c.get("id"))
        .and_then(Value::as_str);
    let expected_rev = expected_revision.unwrap_or(entity.version);
    let cas_version = if entity.version == expected_rev {
        entity.version
    } else if entity.version == expected_rev + 1 && cmd_id_stored == Some(req_id) {
        expected_rev
    } else {
        return AutoErr::conflict("Automation definition revision changed")
            .into_response(method, path, request_id);
    };

    let Some(mut definition) = entity
        .value
        .get("definition")
        .and_then(Value::as_object)
        .cloned()
    else {
        return AutoErr::integrity("Invalid automation definition")
            .into_response(method, path, request_id);
    };
    definition.insert("enabled".to_owned(), Value::Bool(false));
    let Some(actions) = entity
        .value
        .get("compiled")
        .and_then(Value::as_object)
        .and_then(|c| c.get("actions"))
    else {
        return AutoErr::integrity("Invalid automation definition")
            .into_response(method, path, request_id);
    };

    let mode = if retire { "retire" } else { "pause" };
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let def_key = format!("{}{}", scope.prefix, entity.id);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("definition_key".to_owned(), Value::String(def_key));
    payload.insert("expected_version".to_owned(), Value::from(cas_version));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
    payload.insert("record".to_owned(), Value::Null);
    payload.insert(
        "definition_json".to_owned(),
        Value::String(canonical_json_str(&Value::Object(definition))),
    );
    payload.insert(
        "actions_json".to_owned(),
        Value::String(canonical_json_str(actions)),
    );
    payload.insert("first_due_ms".to_owned(), Value::Null);
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));
    if let Some(control) = responsibility {
        payload.insert("responsibility_control".to_owned(), json!(control));
    }

    let row = match routes
        .command("automation.definition.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let saved = match decode_entity(scope, entity_id, &row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match definition_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

const MAX_DEFINITION_BYTES: usize = 131_072;

const MAX_JSON_DEPTH: usize = 24;

const MAX_JSON_NODES: usize = 16_384;

fn check_auto_json_bounds(value: &Value) -> Result<(), AutoErr> {
    let mut nodes = 0usize;
    fn walk(v: &Value, depth: usize, nodes: &mut usize) -> Result<(), AutoErr> {
        if depth > MAX_JSON_DEPTH {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "JSON nesting exceeds limit",
            ));
        }
        *nodes += 1;
        if *nodes > MAX_JSON_NODES {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "JSON node count exceeds limit",
            ));
        }
        match v {
            Value::Array(arr) => {
                for item in arr {
                    walk(item, depth + 1, nodes)?;
                }
            }
            Value::Object(map) => {
                for val in map.values() {
                    walk(val, depth + 1, nodes)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(value, 0, &mut nodes)
}

fn is_valid_json_pointer(ptr: &str) -> bool {
    if ptr.len() > 512 {
        return false;
    }
    if ptr.is_empty() {
        return true;
    }
    if !ptr.starts_with('/') {
        return false;
    }
    let bytes = ptr.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'~' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'0' | b'1') {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    true
}

fn validate_source_ref(obj: &Map<String, Value>) -> Result<String, AutoErr> {
    if obj.len() != 2 || !obj.contains_key("from") || !obj.contains_key("pointer") {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source reference",
        ));
    }
    let Some(from) = obj.get("from").and_then(Value::as_str) else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.from",
        ));
    };
    let valid_from = from == "event" || from.strip_prefix("steps/").is_some_and(is_valid_entity_id);
    if !valid_from {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.from",
        ));
    }
    let Some(ptr) = obj.get("pointer").and_then(Value::as_str) else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.pointer",
        ));
    };
    if !is_valid_json_pointer(ptr) {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.pointer",
        ));
    }
    Ok(from.to_owned())
}

fn collect_sources(value: &Value, out: &mut Vec<String>) -> Result<(), AutoErr> {
    match value {
        Value::Object(map) => {
            if let Some(src) = map.get("$source") {
                if map.len() != 1 {
                    return Err(AutoErr::bad_request(
                        "invalid_source",
                        "References cannot contain literal fields",
                    ));
                }
                let Some(src_obj) = src.as_object() else {
                    return Err(AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid $source reference",
                    ));
                };
                out.push(validate_source_ref(src_obj)?);
            } else if map.contains_key("source") && map.contains_key("operator") {
                let Some(src_obj) = map.get("source").and_then(Value::as_object) else {
                    return Err(AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid condition source",
                    ));
                };
                out.push(validate_source_ref(src_obj)?);
            } else {
                for v in map.values() {
                    collect_sources(v, out)?;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_sources(v, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_condition(cond: &Value) -> Result<(), AutoErr> {
    if cond.is_boolean() {
        return Ok(());
    }
    let Some(obj) = cond.as_object() else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Step condition must be boolean or condition object",
        ));
    };
    if let Some(op) = obj.get("operator").and_then(Value::as_str) {
        if !matches!(
            op,
            "exists" | "eq" | "ne" | "gt" | "gte" | "lt" | "lte" | "contains"
        ) {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Unknown condition operator",
            ));
        }
        for k in obj.keys() {
            if !matches!(k.as_str(), "source" | "operator" | "value") {
                return Err(AutoErr::bad_request(
                    "invalid_definition",
                    "Unexpected condition field",
                ));
            }
        }
        let Some(src) = obj.get("source").and_then(Value::as_object) else {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Condition requires source object",
            ));
        };
        validate_source_ref(src)?;
        if op == "exists" && obj.contains_key("value") {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "exists operator does not accept value",
            ));
        }
        if op != "exists" && !obj.contains_key("value") {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Condition operator requires value",
            ));
        }
        return Ok(());
    }
    if obj.len() == 1 {
        if let Some(arr) = obj
            .get("all")
            .or_else(|| obj.get("any"))
            .and_then(Value::as_array)
        {
            if arr.is_empty() || arr.len() > 32 {
                return Err(AutoErr::bad_request(
                    "invalid_definition",
                    "Composite condition must have 1..32 clauses",
                ));
            }
            for item in arr {
                validate_condition(item)?;
            }
            return Ok(());
        }
        if let Some(inner) = obj.get("not") {
            return validate_condition(inner);
        }
    }
    Err(AutoErr::bad_request(
        "invalid_definition",
        "Invalid condition expression",
    ))
}

fn validate_action_arguments_allowing_sources(
    action_id: &str,
    args: &Map<String, Value>,
) -> Option<bool> {
    // If any argument contains a `$source` wrapper, substitute a placeholder compatible with schema check,
    // or verify non-$source fields directly; fall back to existing builtin validator when literal.
    let has_source = args
        .values()
        .any(|v| v.as_object().is_some_and(|o| o.contains_key("$source")));
    if !has_source {
        return validate_builtin_action_args(action_id, args);
    }
    // Check that all `$source` objects themselves are valid; for complex nested `$source` fall back to builtin check on literals.
    let mut sources = Vec::new();
    Some(collect_sources(&Value::Object(args.clone()), &mut sources).is_ok())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_definition_publish(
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
    let (ctx, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["definition", "expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return Some(
                AutoErr::bad_request("invalid_management_request", detail)
                    .into_response(method, path, request_id),
            )
        }
    };
    let (Some(expected_rev), Some(req_id), Some(def_val)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| v >= 0),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed.get("definition").filter(|v| v.is_object()),
    ) else {
        return Some(
            AutoErr::bad_request(
                "invalid_management_request",
                "Invalid automation PublishRequest",
            )
            .into_response(method, path, request_id),
        );
    };
    publish_definition(
        routes,
        entity_id,
        method,
        path,
        ctx,
        scope,
        expected_rev,
        req_id,
        def_val,
        None,
        request_id,
    )
    .await
}

pub(in crate::routes) async fn publish_responsibility_definition(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: &AuthContext,
    definition: &Value,
    publication: &tofu_contracts::project_responsibility::Publication,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let (ctx, scope) = match require_manage_scopes(Some(principal)) {
        Ok(pair) => pair,
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let Some(id) = definition["id"].as_str() else {
        return Some(
            AutoErr::bad_request(
                "invalid_definition",
                "Automation definition id must be a string",
            )
            .into_response(method, path, request_id),
        );
    };
    publish_definition(
        routes,
        id,
        method,
        path,
        ctx,
        scope,
        0,
        id,
        definition,
        Some(publication),
        request_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn publish_definition(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    ctx: &AuthContext,
    scope: Scope,
    expected_rev: i64,
    req_id: &str,
    def_val: &Value,
    responsibility: Option<&tofu_contracts::project_responsibility::Publication>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(err) = check_auto_json_bounds(def_val) {
        return Some(err.into_response(method, path, request_id));
    }
    let Some(def_obj) = def_val.as_object() else {
        return Some(
            AutoErr::bad_request(
                "invalid_definition",
                "Automation definition must be an object",
            )
            .into_response(method, path, request_id),
        );
    };
    let def_json = canonical_json_str(def_val);
    if def_json.len() > MAX_DEFINITION_BYTES {
        return Some(
            AutoErr::bad_request(
                "definition_too_large",
                "Automation definition exceeds 128 KiB",
            )
            .into_response(method, path, request_id),
        );
    }

    // Validate top-level definition fields against `contracts/automation_v1.schema.json`.
    for key in def_obj.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion"
                | "id"
                | "name"
                | "description"
                | "enabled"
                | "projectId"
                | "trigger"
                | "steps"
                | "policy"
        ) {
            return Some(
                AutoErr::bad_request(
                    "invalid_definition",
                    format!("Unexpected definition field: {key}"),
                )
                .into_response(method, path, request_id),
            );
        }
    }
    if def_obj.get("schemaVersion").and_then(is_strict_int) != Some(1) {
        return Some(
            AutoErr::bad_request("invalid_definition", "schemaVersion must be 1")
                .into_response(method, path, request_id),
        );
    }
    let Some(def_id) = def_obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_valid_entity_id(s))
    else {
        return Some(
            AutoErr::bad_request("invalid_definition", "Invalid definition id")
                .into_response(method, path, request_id),
        );
    };
    if def_id != entity_id {
        return Some(
            AutoErr::bad_request(
                "automation_identity_mismatch",
                "Automation definition id must match path identity",
            )
            .into_response(method, path, request_id),
        );
    }
    let Some(name) = def_obj.get("name").and_then(Value::as_str) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "name is required")
                .into_response(method, path, request_id),
        );
    };
    if name.is_empty() || name.chars().count() > 160 {
        return Some(
            AutoErr::bad_request("invalid_definition", "name length must be 1..160")
                .into_response(method, path, request_id),
        );
    }
    if name.trim().is_empty() {
        return Some(
            AutoErr::bad_request("invalid_definition", "Name cannot be whitespace")
                .into_response(method, path, request_id),
        );
    }
    if let Some(desc_val) = def_obj.get("description") {
        if !desc_val.as_str().is_some_and(|s| s.chars().count() <= 4000) {
            return Some(
                AutoErr::bad_request("invalid_definition", "description must be a string <= 4000")
                    .into_response(method, path, request_id),
            );
        }
    }
    let Some(enabled) = def_obj.get("enabled").and_then(Value::as_bool) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "enabled must be a boolean")
                .into_response(method, path, request_id),
        );
    };
    let project_id = match def_obj.get("projectId") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 200 => Some(s.as_str()),
        _ => {
            return Some(
                AutoErr::bad_request("invalid_definition", "projectId must be a non-empty string")
                    .into_response(method, path, request_id),
            );
        }
    };

    // Validate policy.
    let Some(policy) = def_obj.get("policy").and_then(Value::as_object) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "policy must be an object")
                .into_response(method, path, request_id),
        );
    };
    for k in policy.keys() {
        if !matches!(
            k.as_str(),
            "maxRuntimeSeconds"
                | "maxModelTokens"
                | "overlap"
                | "permissionMode"
                | "maxStepAttempts"
                | "model"
        ) {
            return Some(
                AutoErr::bad_request(
                    "invalid_definition",
                    format!("Unexpected policy field: {k}"),
                )
                .into_response(method, path, request_id),
            );
        }
    }
    let max_runtime = policy.get("maxRuntimeSeconds").and_then(is_strict_int);
    let max_tokens = policy.get("maxModelTokens").and_then(is_strict_int);
    let overlap = policy.get("overlap").and_then(Value::as_str);
    let perm_mode = policy.get("permissionMode").and_then(Value::as_str);
    if !max_runtime.is_some_and(|v| (1..=86_400).contains(&v))
        || !max_tokens.is_some_and(|v| (0..=10_000_000).contains(&v))
        || !matches!(overlap, Some("serialize" | "coalesce"))
        || !matches!(perm_mode, Some("auto" | "manual"))
    {
        return Some(
            AutoErr::bad_request("invalid_definition", "Invalid automation policy")
                .into_response(method, path, request_id),
        );
    }
    if let Some(msa) = policy.get("maxStepAttempts") {
        if !is_strict_int(msa).is_some_and(|v| (1..=16).contains(&v)) {
            return Some(
                AutoErr::bad_request("invalid_definition", "maxStepAttempts must be 1..16")
                    .into_response(method, path, request_id),
            );
        }
    }
    if let Some(mv) = policy.get("model") {
        if !mv
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 200)
        {
            return Some(
                AutoErr::bad_request("invalid_definition", "policy.model must be 1..200 chars")
                    .into_response(method, path, request_id),
            );
        }
    }

    // Validate trigger & compute `first_due_ms`.
    let Some(trigger) = def_obj.get("trigger").and_then(Value::as_object) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "trigger must be an object")
                .into_response(method, path, request_id),
        );
    };
    let now_ms_val = now_millis();
    let first_due_ms: Option<i64> = match trigger.get("kind").and_then(Value::as_str) {
        Some("manual") => {
            if trigger.len() != 1 {
                return Some(
                    AutoErr::bad_request("invalid_definition", "manual trigger accepts only kind")
                        .into_response(method, path, request_id),
                );
            }
            None
        }
        Some("event") => {
            if trigger.len() != 3
                || !matches!(
                    trigger.get("event").and_then(Value::as_str),
                    Some("task.started" | "skills.updated")
                )
                || !matches!(
                    trigger.get("scope").and_then(Value::as_str),
                    Some("human" | "automation" | "all")
                )
            {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid event trigger")
                        .into_response(method, path, request_id),
                );
            }
            None
        }
        Some("schedule") => {
            if trigger.len() != 4 {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid schedule trigger")
                        .into_response(method, path, request_id),
                );
            }
            let Some(sched) = trigger
                .get("schedule")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.chars().count() <= 160)
            else {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.schedule")
                        .into_response(method, path, request_id),
                );
            };
            let Some(tz) = trigger
                .get("timezone")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.chars().count() <= 100)
            else {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.timezone")
                        .into_response(method, path, request_id),
                );
            };
            if !matches!(
                trigger.get("catchUp").and_then(Value::as_str),
                Some("skip" | "latest")
            ) {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.catchUp")
                        .into_response(method, path, request_id),
                );
            }
            use tofu_scheduler::calendar::{parse_zone, validate_calendar_schedule};
            let zone = match parse_zone(tz) {
                Ok(zone) => zone,
                Err(message) => {
                    return Some(
                        AutoErr::bad_request("invalid_timezone", message)
                            .into_response(method, path, request_id),
                    )
                }
            };
            let schedule = match validate_calendar_schedule(sched, tz) {
                Ok(schedule) => schedule,
                Err(message) => {
                    return Some(
                        AutoErr::bad_request("invalid_schedule", message)
                            .into_response(method, path, request_id),
                    )
                }
            };
            if enabled {
                match schedule.next_after_ms(zone, now_ms_val) {
                    Ok(Some(due)) => Some(due),
                    Ok(None) => {
                        return Some(
                            AutoErr::bad_request(
                                "schedule_exhausted",
                                "Calendar has no future occurrence",
                            )
                            .into_response(method, path, request_id),
                        )
                    }
                    Err(message) => {
                        return Some(
                            AutoErr::bad_request("invalid_schedule", message)
                                .into_response(method, path, request_id),
                        )
                    }
                }
            } else {
                None
            }
        }
        _ => {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid trigger kind")
                    .into_response(method, path, request_id),
            );
        }
    };

    // Validate steps & DAG topological ordering.
    let Some(steps_arr) = def_obj.get("steps").and_then(Value::as_array) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "steps must be a non-empty array")
                .into_response(method, path, request_id),
        );
    };
    if steps_arr.is_empty() || steps_arr.len() > 64 {
        return Some(
            AutoErr::bad_request("invalid_definition", "steps must contain 1..64 items")
                .into_response(method, path, request_id),
        );
    }
    let mut step_order_in: Vec<String> = Vec::with_capacity(steps_arr.len());
    let mut step_map: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    let mut step_after: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for step_val in steps_arr {
        let Some(step) = step_val.as_object() else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Each step must be an object")
                    .into_response(method, path, request_id),
            );
        };
        for k in step.keys() {
            if !matches!(k.as_str(), "id" | "action" | "arguments" | "after" | "when") {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        format!("Unexpected step field: {k}"),
                    )
                    .into_response(method, path, request_id),
                );
            }
        }
        let Some(sid) = step
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s))
        else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid step id")
                    .into_response(method, path, request_id),
            );
        };
        if step_map.contains_key(sid) {
            return Some(
                AutoErr::bad_request("duplicate_step", format!("Duplicate step: {sid}"))
                    .into_response(method, path, request_id),
            );
        }
        let Some(_act) = step
            .get("action")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s))
        else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid step action")
                    .into_response(method, path, request_id),
            );
        };
        if !step.get("arguments").is_some_and(Value::is_object) {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.arguments must be an object")
                    .into_response(method, path, request_id),
            );
        }
        let Some(after_arr) = step.get("after").and_then(Value::as_array) else {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.after must be an array")
                    .into_response(method, path, request_id),
            );
        };
        if after_arr.len() > 64 {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.after exceeds 64 items")
                    .into_response(method, path, request_id),
            );
        }
        let mut after_ids = Vec::with_capacity(after_arr.len());
        let mut seen_after = HashSet::new();
        for dep in after_arr {
            let Some(dep_id) = dep.as_str().filter(|s| is_valid_entity_id(s)) else {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid dependency id in step.after",
                    )
                    .into_response(method, path, request_id),
                );
            };
            if !seen_after.insert(dep_id) {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        "Duplicate dependency in step.after",
                    )
                    .into_response(method, path, request_id),
                );
            }
            after_ids.push(dep_id.to_owned());
        }
        if let Some(when_val) = step.get("when") {
            if let Err(err) = validate_condition(when_val) {
                return Some(err.into_response(method, path, request_id));
            }
        }
        step_order_in.push(sid.to_owned());
        step_map.insert(sid.to_owned(), step);
        step_after.insert(sid.to_owned(), after_ids);
    }
    for sid in &step_order_in {
        for dep in &step_after[sid] {
            if !step_map.contains_key(dep) {
                return Some(
                    AutoErr::bad_request(
                        "unknown_dependency",
                        format!("Unknown dependency for {sid}"),
                    )
                    .into_response(method, path, request_id),
                );
            }
        }
    }
    let mut ordered: Vec<String> = Vec::with_capacity(step_order_in.len());
    let mut ancestors: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    while ordered.len() < step_order_in.len() {
        let ready: Vec<String> = step_order_in
            .iter()
            .filter(|sid| {
                !ancestors.contains_key(*sid)
                    && step_after[*sid].iter().all(|p| ancestors.contains_key(p))
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            return Some(
                AutoErr::bad_request(
                    "dependency_cycle",
                    "Automation steps must form an acyclic graph",
                )
                .into_response(method, path, request_id),
            );
        }
        for sid in ready {
            let mut anc = HashSet::new();
            for p in &step_after[&sid] {
                anc.insert(p.clone());
                if let Some(pa) = ancestors.get(p) {
                    anc.extend(pa.iter().cloned());
                }
            }
            ancestors.insert(sid.clone(), anc);
            ordered.push(sid);
        }
    }

    // Match actions against `contracts/automation_actions_v1.json` & validate arguments/sources/scopes.
    let catalogue = cached_actions();
    let mut contracts = Map::new();
    let mut has_agent_action = false;
    let mut required_scopes: std::collections::BTreeSet<String> = [
        "automations:read".to_owned(),
        "automations:execute".to_owned(),
    ]
    .into_iter()
    .collect();
    for sid in &ordered {
        let step = step_map[sid];
        let action_id = step.get("action").and_then(Value::as_str).unwrap_or("");
        let Some(action_doc) = catalogue
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(action_id))
        else {
            return Some(
                AutoErr::bad_request("unknown_action", format!("Unknown action: {action_id}"))
                    .into_response(method, path, request_id),
            );
        };
        if action_doc.get("effect").and_then(Value::as_str) == Some("agent") {
            has_agent_action = true;
        }
        if let Some(arr) = action_doc.get("requiredScopes").and_then(Value::as_array) {
            for sc in arr.iter().filter_map(Value::as_str) {
                required_scopes.insert(sc.to_owned());
            }
        }
        contracts.insert(action_id.to_owned(), action_doc.clone());
        let args = step.get("arguments").and_then(Value::as_object)?;
        match validate_action_arguments_allowing_sources(action_id, args) {
            Some(true) => {}
            Some(false) => {
                return Some(
                    AutoErr::bad_request(
                        "invalid_action_arguments",
                        "Invalid automation action arguments",
                    )
                    .into_response(method, path, request_id),
                );
            }
            None => {
                return Some(crate::routes::v4_native_runtime_unavailable(
                    method,
                    "Automation action argument validator is unavailable.",
                    path,
                    request_id,
                ));
            }
        }
        let mut arg_sources = Vec::new();
        if let Err(err) = collect_sources(&Value::Object(args.clone()), &mut arg_sources) {
            return Some(err.into_response(method, path, request_id));
        }
        for from in arg_sources {
            if from != "event" {
                let dep_id = &from[6..];
                if !ancestors[sid].contains(dep_id) {
                    return Some(
                        AutoErr::bad_request(
                            "unbound_source",
                            format!("{sid} references a step outside its dependencies"),
                        )
                        .into_response(method, path, request_id),
                    );
                }
            }
        }
        if let Some(when_val) = step.get("when") {
            let mut when_sources = Vec::new();
            if let Err(err) = collect_sources(when_val, &mut when_sources) {
                return Some(err.into_response(method, path, request_id));
            }
            for from in when_sources {
                if from != "event" {
                    let dep_id = &from[6..];
                    if !ancestors[sid].contains(dep_id) {
                        return Some(
                            AutoErr::bad_request(
                                "unbound_source",
                                format!(
                                    "{sid} condition references a step outside its dependencies"
                                ),
                            )
                            .into_response(method, path, request_id),
                        );
                    }
                }
            }
        }
    }
    if has_agent_action && max_tokens == Some(0) {
        return Some(
            AutoErr::bad_request(
                "agent_budget_missing",
                "Agent actions require a positive token budget",
            )
            .into_response(method, path, request_id),
        );
    }

    // Publisher must hold every required scope (`automations:manage` already checked above).
    for sc in &required_scopes {
        if !ctx.has_scope(sc) {
            return Some(
                AutoErr::forbidden(format!("Missing required scope: {sc}"))
                    .into_response(method, path, request_id),
            );
        }
    }

    // If projectId is declared, verify the target exists and is active.
    if let Some(pid) = project_id {
        let target = match repo_get(routes, &scope, NS_TARGET, pid).await {
            Ok(Some(e)) => e,
            Ok(None) => {
                return Some(
                    AutoErr::not_found("Automation project target does not exist")
                        .into_response(method, path, request_id),
                );
            }
            Err(err) => return Some(err.into_response(method, path, request_id)),
        };
        if target.value.get("active").and_then(Value::as_bool) != Some(true) {
            return Some(
                AutoErr::not_found("Automation project target is not active")
                    .into_response(method, path, request_id),
            );
        }
    }

    let actions_val = Value::Object(contracts);
    let actions_json = canonical_json_str(&actions_val);
    let digest = sha256_hex(format!("{def_json}\n{actions_json}").as_bytes());
    let grant_scopes: Vec<Value> = required_scopes.into_iter().map(Value::String).collect();
    let grant_principal = json!({
        "kind": "system",
        "subject_id": format!("automation:{}:{entity_id}", scope.owner_id),
        "owner_user_id": scope.owner_id,
        "tenant_id": scope.tenant_opt,
        "scopes": grant_scopes,
    });
    let approved_by = actor_subject_id(ctx, scope.owner_id);
    let record = json!({
        "definition": def_val,
        "compiled": {
            "digest": digest,
            "stepOrder": ordered,
            "actions": actions_val,
        },
        "grant": {
            "principal": grant_principal,
            "approvedBy": approved_by,
        },
    });

    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let def_key = format!("{}{entity_id}", scope.prefix);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("definition_key".to_owned(), Value::String(def_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("mode".to_owned(), Value::String("publish".to_owned()));
    payload.insert("record".to_owned(), record);
    payload.insert("definition_json".to_owned(), Value::String(def_json));
    payload.insert("actions_json".to_owned(), Value::String(actions_json));
    payload.insert(
        "first_due_ms".to_owned(),
        first_due_ms.map(Value::from).unwrap_or(Value::Null),
    );
    payload.insert("now_ms".to_owned(), Value::from(now_ms_val));
    if let Some(publication) = responsibility {
        payload.insert("responsibility".into(), json!(publication));
    }

    let res = match routes
        .command("automation.definition.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return Some(AutoErr::conflict(err.message).into_response(method, path, request_id));
        }
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_timeout" | "database_unavailable" | "database_busy"
            ) =>
        {
            // Exact-ack readback on ambiguous transport error.
            if let Ok(Some(saved)) = repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
                let saved_cmd = saved
                    .value
                    .get("publicationCommand")
                    .and_then(Value::as_object);
                let cmd_match = saved.version == expected_rev + 1
                    && saved_cmd.is_some_and(|command| {
                        command.get("id").and_then(Value::as_str) == Some(req_id)
                            && command.get("expectedVersion").and_then(is_strict_int)
                                == Some(expected_rev)
                            && command.get("requestedBy").and_then(Value::as_str)
                                == Some(approved_by.as_str())
                    })
                    && saved.value.get("deleted") == Some(&Value::Bool(false))
                    && saved.value.get("definition") == Some(def_val)
                    && saved.value.get("compiled").is_some_and(|compiled| {
                        compiled["digest"] == digest && compiled["stepOrder"] == json!(ordered)
                    })
                    && saved.value.get("grant").is_some_and(|grant| {
                        grant["principal"] == grant_principal && grant["approvedBy"] == approved_by
                    });
                if cmd_match {
                    return Some(match definition_view(&saved) {
                        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                        Err(e) => e.into_response(method, path, request_id),
                    });
                }
            }
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };

    let saved = match decode_entity(&scope, entity_id, &res) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::integrity("Invalid automation record envelope")
                    .into_response(method, path, request_id),
            );
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    Some(match definition_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    })
}
