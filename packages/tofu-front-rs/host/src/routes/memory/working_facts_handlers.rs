//! Working facts graph read, mutation, review projection, and consumer inspection handlers.

use super::*;

pub(super) fn working_facts_key(owner: i64, tenant: Option<&str>, conv_id: &str) -> String {
    working_facts_records::key(owner as u64, tenant, conv_id, sha256_hex)
}

fn project_fact_graph(facts: &Map<String, Value>, quoted: &QuotedSources) -> Option<Vec<Value>> {
    tofu_memory::working_facts::project_graph(facts, |source| quoted.state(source))
}

pub(super) async fn handle_read_working_facts(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Explicit conversation ownership verification matching `FactRepository.__init__`.
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let scope = ScopedRecord::new(owner_id as u64, tenant, conv_id, sha256_hex);
    let row = match routes.query("record.get", scope.request()).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let view = match scope.view(&row) {
        Ok(view) => view,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };
    let empty_document = Map::new();
    let (value_obj, revision) =
        view.map_or((&empty_document, 0), |view| (view.document, view.revision));
    let empty = Map::new();
    let facts_map = value_obj
        .get("facts")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let quoted = match QuotedSources::load(routes, owner_id, tenant, conv_id, value_obj, &[]).await
    {
        Ok(sources) => sources,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let Some(projected_facts) = project_fact_graph(facts_map, &quoted) else {
        return Some(v4_internal_error(
            method,
            "Working facts graph is invalid",
            path,
            request_id,
        ));
    };
    let data = json!({
        "conversationId": conv_id,
        "facts": projected_facts,
        "revision": revision,
        "schemaVersion": 1,
        "semantics": WORKING_FACTS_SEMANTICS,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

fn working_fact_record_problem(
    method: &Method,
    error: RecordError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match error {
        RecordError::ScopeMismatch => v4_not_found(method, "not_found", path, request_id),
        RecordError::InvalidRecord => {
            v4_internal_error(method, "Working facts record is invalid", path, request_id)
        }
        RecordError::Full => v4_bad_request(
            method,
            "Working facts record is full; existing evidence was preserved",
            path,
            request_id,
        ),
        RecordError::RevisionExhausted => v4_bad_request(
            method,
            "Working facts revision is exhausted",
            path,
            request_id,
        ),
    }
}

fn canonical_digest(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned());
    sha256_hex(encoded.as_bytes())
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn principal_subject_id(principal: Option<&AuthContext>, owner_id: i64) -> String {
    principal
        .map(|ctx| ctx.key_id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("user:{owner_id}"))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_update_working_facts(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if body.len() > WORKING_FACTS_MAX_REQUEST_BYTES {
        let mb = (WORKING_FACTS_MAX_REQUEST_BYTES as f64) / (1024.0 * 1024.0);
        return Some(v4_problem(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Payload too large",
            &format!("Payload too large (max {mb:.1} MB)"),
            path,
            request_id,
        ));
    }
    const ALL_COMMAND_FIELDS: &[&str] = &[
        "action", "id", "kind", "note", "revision", "sources", "text",
    ];
    let parsed = match parse_json_body(body, headers, false, true, Some(ALL_COMMAND_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let action = match parsed.get("action").and_then(Value::as_str) {
        Some(a @ ("record" | "correct" | "confirm" | "retract")) => a,
        _ => {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactCommand: action must be record, correct, confirm, or retract",
                path,
                request_id,
            ));
        }
    };
    let proposal = if action == "record" {
        match RecordProposal::parse(&parsed) {
            Ok(proposal) => Some(proposal),
            Err(message) => return Some(v4_bad_request(method, message, path, request_id)),
        }
    } else {
        None
    };
    let (expected_revision, committed_revision) = if let Some(proposal) = &proposal {
        (proposal.revision, proposal.next_revision)
    } else {
        let Some(revision) = parsed
            .get("revision")
            .and_then(is_strict_int)
            .filter(|r| *r >= 0)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactCommand: revision must be a non-negative integer",
                path,
                request_id,
            ));
        };
        let Some(next) = revision.checked_add(1) else {
            return Some(v4_bad_request(
                method,
                "Working facts revision is exhausted",
                path,
                request_id,
            ));
        };
        (revision, next)
    };

    if proposal.is_none() {
        // Owner decision: correct | confirm | retract
        if parsed.contains_key("kind") || parsed.contains_key("sources") {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: unexpected property",
                path,
                request_id,
            ));
        }
        let valid_id = parsed
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128);
        if !valid_id {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: id is required",
                path,
                request_id,
            ));
        }
        let Some(note) = parsed.get("note").and_then(Value::as_str) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: note is required",
                path,
                request_id,
            ));
        };
        if note.is_empty() || note.chars().count() > 2000 {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: note length must be 1..=2000",
                path,
                request_id,
            ));
        }
        if let Some(tval) = parsed.get("text") {
            let Some(ts) = tval.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactOwnerDecision: text must be a string",
                    path,
                    request_id,
                ));
            };
            if ts.is_empty() || ts.chars().count() > 2000 {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactOwnerDecision: text length must be 1..=2000",
                    path,
                    request_id,
                ));
            }
        }
        if note.trim().is_empty() {
            return Some(v4_bad_request(
                method,
                "Describe the basis of the owner decision",
                path,
                request_id,
            ));
        }
    }

    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Verify conversation ownership.
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let scope = ScopedRecord::new(owner_id as u64, tenant, conv_id, sha256_hex);
    let get_payload = scope.request();
    let row = match routes.query("record.get", get_payload.clone()).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let (mut document, current_revision) = match scope.into_document(row) {
        Ok(current) => current,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };

    let existing_facts = document
        .get("facts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if current_revision != expected_revision {
        return Some(v4_conflict(
            method,
            "Working facts changed; reload before editing",
            path,
            request_id,
        ));
    }

    let subject_id = principal_subject_id(principal, owner_id);
    let now = now_millis();
    let mut facts_map = existing_facts;
    let proposed = proposal
        .as_ref()
        .map_or(&[][..], |proposal| proposal.sources);
    let quoted =
        match QuotedSources::load(routes, owner_id, tenant, conv_id, &document, proposed).await {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };

    let target_id = if let Some(proposal) = proposal {
        match proposal.apply(
            &mut facts_map,
            ProposalAuthor {
                subject: &subject_id,
                task: "",
                now_ms: now,
            },
            || random_hex(16).map(|hex| format!("wf_{hex}")),
            |source| quoted.state(source),
            |source| quoted.quote(source).is_some(),
        ) {
            Ok(id) => id,
            Err(ProposalError::Invalid(message)) => {
                return Some(v4_bad_request(method, &message, path, request_id));
            }
            Err(ProposalError::Missing) => {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            Err(ProposalError::Conflict) => {
                return Some(v4_conflict(
                    method,
                    "A source changed or is unavailable; acquire its current version",
                    path,
                    request_id,
                ));
            }
            Err(ProposalError::Forbidden) => {
                return Some(v4_forbidden(
                    method,
                    "An agent cannot overwrite an owner-confirmed, corrected or retracted fact",
                    path,
                    request_id,
                ));
            }
            Err(ProposalError::InvalidSnapshot) => {
                return Some(v4_internal_error(
                    method,
                    "Working facts graph is invalid",
                    path,
                    request_id,
                ));
            }
            Err(ProposalError::AllocationFailed(message)) => {
                return Some(v4_internal_error(method, &message, path, request_id));
            }
        }
    } else {
        // Owner decision: confirm | correct | retract
        let Some(identifier) = parsed.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: id is required",
                path,
                request_id,
            ));
        };
        let Some(note) = parsed
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: note is required",
                path,
                request_id,
            ));
        };
        if !facts_map.contains_key(&identifier) {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        if action == "confirm" {
            let Some(projected_before) = project_fact_graph(&facts_map, &quoted) else {
                return Some(v4_internal_error(
                    method,
                    "Working facts graph is invalid",
                    path,
                    request_id,
                ));
            };
            let status_before = projected_before
                .iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(identifier.as_str()))
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            if matches!(status_before, "stale" | "unavailable" | "withdrawn") {
                return Some(v4_conflict(
                    method,
                    "Current source bindings are required before confirmation",
                    path,
                    request_id,
                ));
            }
        }
        let Some(fact) = facts_map
            .get_mut(&identifier)
            .and_then(Value::as_object_mut)
        else {
            return Some(v4_internal_error(
                method,
                "Working fact entry is invalid",
                path,
                request_id,
            ));
        };
        if action == "correct" {
            let replacement = parsed.get("text").and_then(Value::as_str).unwrap_or("");
            if replacement.trim().is_empty() {
                return Some(v4_bad_request(
                    method,
                    "A correction requires replacement text",
                    path,
                    request_id,
                ));
            }
            fact.insert("text".to_owned(), Value::String(replacement.to_owned()));
            fact.insert(
                "kind".to_owned(),
                Value::String("owner_assertion".to_owned()),
            );
            fact.insert("sources".to_owned(), Value::Array(Vec::new()));
            fact.insert("active".to_owned(), Value::Bool(true));
        } else if action == "confirm" {
            fact.insert("kind".to_owned(), Value::String("reviewed".to_owned()));
            fact.insert("active".to_owned(), Value::Bool(true));
        } else {
            fact.insert("active".to_owned(), Value::Bool(false));
        }
        let prev_rev = fact.get("revision").and_then(Value::as_i64).unwrap_or(0);
        fact.insert("revision".to_owned(), Value::from(prev_rev + 1));
        fact.insert("actor".to_owned(), Value::String("owner".to_owned()));
        fact.insert("subject".to_owned(), Value::String(subject_id));
        fact.insert("note".to_owned(), Value::String(note));
        fact.insert("updatedAt".to_owned(), Value::from(now));
        identifier
    };

    document.insert("facts".to_owned(), Value::Object(facts_map.clone()));
    tofu_memory::working_facts::prune_seals(&mut document, "file", "_fileSources");
    tofu_memory::working_facts::prune_seals(&mut document, "tool_result", "_toolSources");
    let mut write = match scope.prepare_write(document, expected_revision, sha256_hex) {
        Ok(write) => write,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };
    let put_payload = std::mem::take(&mut write.request);
    match routes
        .command("record.put", put_payload, Some(write.command_id.clone()))
        .await
    {
        Ok(receipt) if write.matches_receipt(&receipt) => {}
        Ok(_) => {
            return Some(v4_internal_error(
                method,
                "Working facts write was not acknowledged",
                path,
                request_id,
            ));
        }
        Err(error) if error.code == "database_conflict" => {
            return Some(v4_conflict(
                method,
                "Working facts changed; reload before editing",
                path,
                request_id,
            ));
        }
        Err(error) => {
            let readback_confirmed = if matches!(
                error.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            ) {
                matches!(routes.query("record.get", get_payload).await,
                    Ok(record) if write.matches_readback(&record))
            } else {
                false
            };
            if !readback_confirmed {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    let Some(projected_after) = project_fact_graph(&facts_map, &quoted) else {
        return Some(v4_internal_error(
            method,
            "Working facts graph is invalid",
            path,
            request_id,
        ));
    };
    let selected: Vec<Value> = projected_after
        .into_iter()
        .filter(|v| v.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
        .collect();
    let data = json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "revision": committed_revision,
        "facts": selected,
        "semantics": WORKING_FACTS_SEMANTICS,
    });
    Some(v4_json_response(method, StatusCode::OK, &data, request_id))
}

/// Recheck only the facts selected by an owned review and their dependencies.
pub(crate) async fn project_review_facts(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    conversation: &str,
    ids: BTreeSet<String>,
) -> Result<Map<String, Value>, crate::routes::RouteStorageError> {
    if ids.is_empty() {
        return Ok(Map::new());
    }
    let scope = ScopedRecord::new(owner as u64, tenant, conversation, sha256_hex);
    let row = routes.query("record.get", scope.request()).await?;
    let mut document = match scope.into_document(row) {
        Ok((document, _)) => document,
        Err(RecordError::ScopeMismatch) => return Ok(Map::new()),
        Err(_) => {
            return Err(crate::routes::RouteStorageError::new(
                "database_internal",
                "Working facts record is invalid",
                false,
                None,
                None,
            ))
        }
    };
    let mut available = document
        .remove("facts")
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    let mut selected = Map::new();
    let mut pending: Vec<_> = ids.into_iter().collect();
    while let Some(id) = pending.pop() {
        let Some(fact) = available.remove(&id) else {
            continue;
        };
        if let Some(sources) = fact["sources"].as_array() {
            pending.extend(sources.iter().filter_map(|source| {
                if source["kind"] == "fact" {
                    source["id"].as_str().map(str::to_owned)
                } else {
                    None
                }
            }));
        }
        selected.insert(id, fact);
    }
    document.insert("facts".into(), Value::Object(selected));
    let quoted = QuotedSources::load(routes, owner, tenant, conversation, &document, &[]).await?;
    let facts = document["facts"].as_object().expect("selected fact graph");
    let view = project_fact_graph(facts, &quoted).ok_or_else(|| {
        crate::routes::RouteStorageError::new(
            "database_internal",
            "Working facts graph is invalid",
            false,
            None,
            None,
        )
    })?;
    Ok(view
        .into_iter()
        .filter_map(|fact| Some((fact["id"].as_str()?.to_owned(), fact)))
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_read_working_fact_consumers(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let page_size = match query_param(query, "limit") {
        None => WORKING_FACT_CONSUMER_DEFAULT_PAGE,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if (1..=WORKING_FACT_CONSUMER_MAX_PAGE as i64).contains(&n) => n as usize,
            Ok(_) => {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactConsumersQuery: limit out of range",
                    path,
                    request_id,
                ));
            }
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "limit must be an integer",
                    path,
                    request_id,
                ));
            }
        },
    };
    let cursor = query_param(query, "cursor").unwrap_or_default();
    if !cursor.is_empty() && !is_lower_hex_64(&cursor) {
        return Some(v4_bad_request(
            method,
            "Invalid WorkingFactConsumersQuery: cursor format invalid",
            path,
            request_id,
        ));
    }
    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Verify conversation ownership.
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let scope_key = working_facts_key(owner_id, tenant, conv_id);
    let prefix = format!("{scope_key}:");

    // Read consumer rows.
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(working_facts_records::CONSUMERS.to_owned()),
    );
    list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    list_payload.insert(
        "after_key".to_owned(),
        Value::String(if cursor.is_empty() {
            String::new()
        } else {
            format!("{prefix}{cursor}")
        }),
    );
    list_payload.insert("limit".to_owned(), Value::from((page_size + 1) as i64));
    list_payload.insert(working_facts_records::CONVERSATION.into(), json!(conv_id));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query("record.list", list_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    // Read working facts graph to assess consumer dependencies.
    let mut facts_payload = Map::new();
    facts_payload.insert(
        "namespace".to_owned(),
        Value::String(working_facts_records::FACTS.to_owned()),
    );
    facts_payload.insert("key".to_owned(), Value::String(scope_key));
    facts_payload.insert(working_facts_records::CONVERSATION.into(), json!(conv_id));
    facts_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let facts_row = match routes.query("record.get", facts_payload).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let (facts_revision, current_map) = if facts_row.is_null() {
        (0i64, HashMap::new())
    } else {
        let Some(row_obj) = facts_row.as_object() else {
            return Some(v4_internal_error(
                method,
                "Working facts record is invalid",
                path,
                request_id,
            ));
        };
        let Some(value_obj) = row_obj.get("value").and_then(Value::as_object) else {
            return Some(v4_internal_error(
                method,
                "Working facts record is invalid",
                path,
                request_id,
            ));
        };
        let stored_owner = value_obj.get("owner").and_then(Value::as_i64);
        let stored_tenant = match value_obj.get("tenant") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Null) | None => None,
            _ => return Some(v4_not_found(method, "not_found", path, request_id)),
        };
        let stored_conv = value_obj.get("conversationId").and_then(Value::as_str);
        if stored_owner != Some(owner_id) || stored_tenant != tenant || stored_conv != Some(conv_id)
        {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        let rev = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        let empty = Map::new();
        let fmap = value_obj
            .get("facts")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let quoted = match QuotedSources::load(routes, owner_id, tenant, conv_id, value_obj, &[])
            .await
        {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        let Some(projected) = project_fact_graph(fmap, &quoted) else {
            return Some(v4_internal_error(
                method,
                "Working facts graph is invalid",
                path,
                request_id,
            ));
        };
        let by_id: HashMap<String, Value> = projected
            .into_iter()
            .filter_map(|v| Some((v.get("id")?.as_str()?.to_owned(), v)))
            .collect();
        (rev, by_id)
    };

    let has_more = rows.len() > page_size;
    let visible = &rows[..rows.len().min(page_size)];
    let mut consumers: Vec<Value> = Vec::with_capacity(visible.len());

    for row in visible {
        let Some(row_obj) = row.as_object() else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let Some(row_key) = row_obj.get("key").and_then(Value::as_str) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let Some(doc) = row_obj.get("value").and_then(Value::as_object) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let doc_owner = doc.get("owner").and_then(Value::as_i64);
        let doc_tenant = match doc.get("tenant") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Null) | None => None,
            _ => return Some(v4_not_found(method, "not_found", path, request_id)),
        };
        let doc_conv = doc.get("conversationId").and_then(Value::as_str);
        let Some(task_id) = doc.get("taskId").and_then(Value::as_str) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let expected_key = format!(
            "{prefix}{}",
            canonical_digest(&Value::String(task_id.to_owned()))
        );
        if doc_owner != Some(owner_id)
            || doc_tenant != tenant
            || doc_conv != Some(conv_id)
            || row_key != expected_key
        {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }

        let empty_map = Map::new();
        let prepared_map = doc
            .get("prepared")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let confirmed_map = doc
            .get("confirmed")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let pending_map = doc
            .get("pending")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let uncertain_map = doc
            .get("uncertain")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);

        let mut prepared_keys: Vec<&String> = prepared_map.keys().collect();
        prepared_keys.sort();
        let mut dependencies: Vec<Value> = Vec::with_capacity(prepared_keys.len());
        let mut uncertain = false;
        for identifier in prepared_keys {
            let prep_arr = prepared_map
                .get(identifier)
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2);
            let Some(prep_arr) = prep_arr else {
                continue;
            };
            let p0 = prep_arr[0].as_i64().unwrap_or(0);
            let p1 = prep_arr[1].as_i64().unwrap_or(0);
            let conf_arr = confirmed_map
                .get(identifier)
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2);
            let conf_pair =
                conf_arr.map(|a| (a[0].as_i64().unwrap_or(0), a[1].as_i64().unwrap_or(0)));
            let unconfirmed = pending_map.contains_key(identifier)
                || uncertain_map.contains_key(identifier)
                || conf_pair != Some((p0, p1));
            let mut reasons: Vec<&str> = Vec::new();
            if unconfirmed {
                uncertain = true;
                reasons.push("provider_consumption_not_fully_confirmed");
            }
            let fact = current_map.get(identifier);
            let (mut status, src_reasons) = tofu_memory::working_facts::assess_dependency(
                fact.and_then(Value::as_object),
                p0,
                p1,
            );
            reasons.extend(src_reasons);
            if status == "current" {
                status = if unconfirmed {
                    "unconfirmed"
                } else {
                    "current"
                };
            }
            dependencies.push(json!({
                "id": identifier,
                "preparedFirstRevision": p0,
                "preparedLastRevision": p1,
                "confirmedFirstRevision": conf_pair.map(|(c0, _)| Value::from(c0)).unwrap_or(Value::Null),
                "confirmedLastRevision": conf_pair.map(|(_, c1)| Value::from(c1)).unwrap_or(Value::Null),
                "currentRevision": fact.and_then(|f| f.get("revision")).cloned().unwrap_or(Value::Null),
                "status": status,
                "reasons": reasons,
            }));
        }
        let requires_revalidation = dependencies.iter().any(|dep| {
            matches!(
                dep.get("status").and_then(Value::as_str),
                Some("changed" | "unavailable" | "needs_review")
            )
        });
        consumers.push(json!({
            "taskId": task_id,
            "turnId": doc.get("turnId").cloned().unwrap_or_else(|| Value::String(String::new())),
            "attemptId": doc.get("attemptId").cloned().unwrap_or_else(|| Value::String(String::new())),
            "dependencies": dependencies,
            "requiresRevalidation": requires_revalidation,
            "consumptionUncertain": uncertain,
            "updatedAt": doc.get("updatedAt").cloned().unwrap_or_else(|| Value::from(0)),
        }));
    }

    let next_cursor = if has_more {
        visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .unwrap_or("")
            .to_owned()
    } else {
        String::new()
    };

    let data = json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "factsRevision": facts_revision,
        "coverage": WORKING_FACT_CONSUMERS_COVERAGE,
        "consumers": consumers,
        "nextCursor": next_cursor,
        "semantics": WORKING_FACT_CONSUMERS_SEMANTICS,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}
