//! Automation route error types, scope resolution, validation, repository helpers, and view projections.

use super::*;

pub(super) struct AutoErr {
    pub(super) code: &'static str,
    pub(super) detail: String,
    status: StatusCode,
}

impl AutoErr {
    pub(super) fn bad_request(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            status: StatusCode::BAD_REQUEST,
        }
    }

    pub(super) fn not_found(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_not_found",
            detail: detail.into(),
            status: StatusCode::NOT_FOUND,
        }
    }

    pub(super) fn conflict(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_conflict",
            detail: detail.into(),
            status: StatusCode::CONFLICT,
        }
    }

    pub(super) fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            code: "forbidden",
            detail: detail.into(),
            status: StatusCode::FORBIDDEN,
        }
    }

    pub(super) fn integrity(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_storage_integrity",
            detail: detail.into(),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(super) fn into_response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        if self.status == StatusCode::INTERNAL_SERVER_ERROR {
            return crate::routes::v4_internal_error(
                method,
                "Internal server error",
                path,
                request_id,
            );
        }
        v4_problem_with_code(
            method,
            self.status,
            self.code,
            &self.detail,
            path,
            request_id,
        )
    }
}

pub(super) enum AutoFetchErr {
    Domain(AutoErr),
    Storage(RouteStorageError),
}

impl AutoFetchErr {
    pub(super) fn into_response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        match self {
            Self::Domain(err) => err.into_response(method, path, request_id),
            Self::Storage(err) => v4_storage_problem(method, &err, path, request_id, false),
        }
    }
}

pub(super) struct Scope {
    pub(super) owner_id: i64,
    pub(super) tenant_opt: Option<String>,
    pub(super) prefix: String,
}

pub(super) fn scope_from_principal(principal: Option<&AuthContext>) -> Option<Scope> {
    let owner_id = require_owner_id(principal)?;
    let tenant_str = tenant_id_str(principal);
    let tenant_opt = (!tenant_str.is_empty()).then_some(tenant_str.clone());
    let digest = sha256_hex(tenant_str.as_bytes());
    let prefix = format!("{owner_id}:{}:", &digest[..32]);
    Some(Scope {
        owner_id,
        tenant_opt,
        prefix,
    })
}

pub(super) fn is_valid_entity_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 160 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(super) fn is_valid_history_cursor(cursor: &str) -> bool {
    let Some((digits, id)) = cursor.split_once(':') else {
        return false;
    };
    digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_digit()) && is_valid_entity_id(id)
}

pub(super) fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn is_valid_project_id(id: &str) -> bool {
    id.strip_prefix("project_").is_some_and(is_lower_hex_64)
}

pub(super) fn parse_pagination(
    query: Option<&str>,
    cursor_name: &str,
) -> Result<(usize, String), AutoErr> {
    let pairs = parse_query_pairs(query);
    let mut seen = HashSet::new();
    let mut limit_raw: Option<String> = None;
    let mut cursor_val = String::new();
    for (k, v) in pairs {
        if (k != "limit" && k != cursor_name) || !seen.insert(k.clone()) {
            return Err(AutoErr::bad_request(
                "invalid_pagination",
                "Invalid automation page query",
            ));
        }
        if k == "limit" {
            limit_raw = Some(v);
        } else {
            cursor_val = v;
        }
    }
    let limit = match limit_raw {
        None => 8usize,
        Some(raw) => {
            if raw.is_empty() || raw.len() > 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(AutoErr::bad_request(
                    "invalid_page_limit",
                    "Invalid automation page limit",
                ));
            }
            let n = raw.parse::<usize>().unwrap_or(0);
            if !(1..=MAX_PAGE_ROWS).contains(&n) {
                return Err(AutoErr::bad_request(
                    "invalid_page_limit",
                    "Automation page limit must be 1..8",
                ));
            }
            n
        }
    };
    Ok((limit, cursor_val))
}

#[derive(Clone)]
pub(super) struct VersionedEntity {
    pub(super) id: String,
    pub(super) version: i64,
    pub(super) value: Map<String, Value>,
}

pub(super) fn decode_entity(
    scope: &Scope,
    entity_id: &str,
    row: &Value,
) -> Result<Option<VersionedEntity>, AutoErr> {
    if row.is_null() {
        return Ok(None);
    }
    let Some(row_obj) = row.as_object() else {
        return Err(AutoErr::integrity("Invalid automation record envelope"));
    };
    let Some(version) = row_obj
        .get("version")
        .and_then(is_strict_int)
        .filter(|v| *v >= 1)
    else {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    };
    let Some(value) = row_obj.get("value").and_then(Value::as_object) else {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    };
    let stored_owner = value.get("ownerId").and_then(is_strict_int);
    let stored_tenant = match value.get("tenantId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(AutoErr::integrity("Invalid automation record identity")),
    };
    let stored_id = value.get("id").and_then(Value::as_str);
    if stored_owner != Some(scope.owner_id)
        || stored_tenant != scope.tenant_opt.as_deref()
        || stored_id != Some(entity_id)
    {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    }
    Ok(Some(VersionedEntity {
        id: entity_id.to_owned(),
        version,
        value: value.clone(),
    }))
}

pub(super) async fn repo_get(
    routes: &NativeRoutes,
    scope: &Scope,
    namespace: &'static str,
    entity_id: &str,
) -> Result<Option<VersionedEntity>, AutoFetchErr> {
    if !is_valid_entity_id(entity_id) {
        return Err(AutoFetchErr::Domain(AutoErr::bad_request(
            "invalid_entity_id",
            "Invalid automation entity id",
        )));
    }
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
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
    decode_entity(scope, entity_id, &row).map_err(AutoFetchErr::Domain)
}

pub(super) async fn repo_page(
    routes: &NativeRoutes,
    scope: &Scope,
    namespace: &'static str,
    limit: usize,
    after: &str,
) -> Result<(Vec<VersionedEntity>, String), AutoFetchErr> {
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(scope.prefix.clone()));
    payload.insert("limit".to_owned(), Value::from(limit as i64));
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert(
        "automation_tenant".to_owned(),
        json!(scope.tenant_opt.as_deref().unwrap_or_default()),
    );
    if !after.is_empty() {
        if !is_valid_entity_id(after) {
            return Err(AutoFetchErr::Domain(AutoErr::bad_request(
                "invalid_entity_id",
                "Invalid automation entity id",
            )));
        }
        payload.insert(
            "after_key".to_owned(),
            Value::String(format!("{}{after}", scope.prefix)),
        );
    }
    let raw = routes
        .query("record.list", payload)
        .await
        .map_err(AutoFetchErr::Storage)?;
    let Some(rows) = raw.as_array() else {
        return Err(AutoFetchErr::Domain(AutoErr::integrity(
            "Invalid automation page",
        )));
    };
    if rows.len() > limit {
        return Err(AutoFetchErr::Domain(AutoErr::integrity(
            "Invalid automation page",
        )));
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Automation page escaped its owner",
            )));
        };
        let Some(entity_id) = key.strip_prefix(&scope.prefix) else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Automation page escaped its owner",
            )));
        };
        if !is_valid_entity_id(entity_id) {
            return Err(AutoFetchErr::Domain(AutoErr::bad_request(
                "invalid_entity_id",
                "Invalid automation entity id",
            )));
        }
        let Some(entity) = decode_entity(scope, entity_id, row).map_err(AutoFetchErr::Domain)?
        else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Invalid automation record envelope",
            )));
        };
        items.push(entity);
    }
    let next_cursor = if items.len() == limit {
        items.last().map(|e| e.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    Ok((items, next_cursor))
}

pub(super) fn definition_view(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let def = val
        .get("definition")
        .and_then(Value::as_object)
        .ok_or_else(|| AutoErr::integrity("Invalid automation definition"))?;
    let digest = val
        .get("compiled")
        .and_then(Value::as_object)
        .and_then(|c| c.get("digest"))
        .cloned()
        .ok_or_else(|| AutoErr::integrity("Invalid automation definition"))?;
    let deleted = val.get("deleted").and_then(Value::as_bool).unwrap_or(false);
    let has_grant = match val.get("grant") {
        None | Some(Value::Null) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Bool(b)) => *b,
        _ => true,
    };
    let enabled = def.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let status = if deleted {
        "retired"
    } else if !has_grant {
        "draft"
    } else if enabled {
        "published"
    } else {
        "paused"
    };
    Ok(json!({
        "id": entity.id,
        "revision": entity.version,
        "definition": Value::Object(def.clone()),
        "digest": digest,
        "status": status,
        "updatedAt": val.get("updatedAt").cloned().unwrap_or(Value::Null),
    }))
}

pub(super) fn run_view(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(entity.id.clone()));
    out.insert("revision".to_owned(), Value::from(entity.version));
    for field in [
        "definitionId",
        "definitionRevision",
        "definitionDigest",
        "status",
        "createdAt",
        "updatedAt",
        "deadlineAt",
        "trigger",
        "completedAt",
        "cancelReason",
    ] {
        if let Some(v) = val.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    let steps_obj = val
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| AutoErr::integrity("Invalid automation run steps"))?;
    let mut steps_out = Map::new();
    for (step_key, step_val) in steps_obj {
        let Some(sobj) = step_val.as_object() else {
            return Err(AutoErr::integrity("Invalid automation run step"));
        };
        let mut s_out = Map::new();
        for f in [
            "status",
            "attempts",
            "arguments",
            "output",
            "error",
            "startedAt",
            "completedAt",
        ] {
            if let Some(v) = sobj.get(f) {
                s_out.insert(f.to_owned(), v.clone());
            }
        }
        if let Some(approval) = sobj.get("approval").and_then(Value::as_object) {
            let mut a_out = Map::new();
            a_out.insert(
                "requestId".to_owned(),
                approval.get("requestId").cloned().unwrap_or(Value::Null),
            );
            a_out.insert(
                "approvedAt".to_owned(),
                approval.get("approvedAt").cloned().unwrap_or(Value::Null),
            );
            s_out.insert("approval".to_owned(), Value::Object(a_out));
        }
        steps_out.insert(step_key.clone(), Value::Object(s_out));
    }
    out.insert("steps".to_owned(), Value::Object(steps_out));
    Ok(Value::Object(out))
}

pub(super) fn validate_and_project_binding(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let contract_ok = val.get("contract").and_then(Value::as_str) == Some(PROJECT_CONTRACT);
    let active = val.get("active").and_then(Value::as_bool);
    let root = val.get("root").and_then(Value::as_str).filter(|s| {
        !s.is_empty() && s.chars().count() <= PROJECT_ROOT_MAX_CHARS && !s.contains('\0')
    });
    let label = val
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_LABEL_MAX_CHARS);
    let created_at = val
        .get("createdAt")
        .and_then(is_strict_int)
        .filter(|n| (1..=SAFE_INTEGER_MAX).contains(n));
    let updated_at = val
        .get("updatedAt")
        .and_then(is_strict_int)
        .filter(|n| (1..=SAFE_INTEGER_MAX).contains(n));
    let (Some(active), Some(root), Some(label), Some(created_at), Some(updated_at)) =
        (active, root, label, created_at, updated_at)
    else {
        return Err(AutoErr::integrity("Invalid project binding"));
    };
    let expected_id = format!("project_{}", sha256_hex(root.as_bytes()));
    if !contract_ok || entity.version > SAFE_INTEGER_MAX || expected_id != entity.id {
        return Err(AutoErr::integrity("Invalid project binding"));
    }
    Ok(json!({
        "revision": entity.version,
        "id": entity.id,
        "root": root,
        "label": label,
        "active": active,
        "createdAt": created_at,
        "updatedAt": updated_at,
    }))
}

pub(super) fn is_valid_request_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(super) fn canonical_json_str(value: &Value) -> String {
    serde_json::to_string(&sort_json_value(value)).unwrap_or_else(|_| "{}".to_owned())
}

pub(in crate::routes) fn actor_subject_id(principal: &AuthContext, owner_id: i64) -> String {
    if !principal.key_id.is_empty() {
        principal.key_id.clone()
    } else {
        format!("user:{owner_id}")
    }
}

pub(super) fn require_manage_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read") || !ctx.has_scope("automations:manage") {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn lexical_normpath(raw: &str) -> String {
    let path = Path::new(raw);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized.to_string_lossy().into_owned()
}

pub(super) fn canonical_project_root(
    value: &str,
    must_exist: bool,
    follow_aliases: bool,
) -> Result<String, AutoErr> {
    if value.is_empty()
        || value.contains('\0')
        || value.chars().count() > PROJECT_ROOT_MAX_CHARS
        || !Path::new(value).is_absolute()
    {
        return Err(AutoErr::bad_request(
            "invalid_project_root",
            "Project root must be an absolute bounded path",
        ));
    }
    let root = if follow_aliases {
        let resolved = std::fs::canonicalize(value).map_err(|_| {
            AutoErr::bad_request("invalid_project_root", "Project root is unavailable")
        })?;
        if must_exist && !resolved.is_dir() {
            return Err(AutoErr::bad_request(
                "invalid_project_root",
                "Project root is unavailable",
            ));
        }
        resolved.to_string_lossy().into_owned()
    } else {
        let norm = lexical_normpath(value);
        if must_exist && !Path::new(&norm).is_dir() {
            return Err(AutoErr::bad_request(
                "invalid_project_root",
                "Project root is unavailable",
            ));
        }
        norm
    };
    if root.chars().count() > PROJECT_ROOT_MAX_CHARS {
        return Err(AutoErr::bad_request(
            "invalid_project_root",
            "Canonical project root exceeds its bound",
        ));
    }
    Ok(root)
}
