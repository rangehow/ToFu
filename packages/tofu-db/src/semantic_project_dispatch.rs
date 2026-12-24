//! Owner-scoped segmented dispatch persistence using existing document IR.
//! Head CAS and child mutations share one authority transaction/receipt. No
//! dispatch authorization, executors, caches, queues or physical storage here.

use super::*;
use crate::generated_project_dispatch_storage as contract;
use std::collections::BTreeSet;

fn identity(value: Option<&Value>, empty: bool) -> Result<&str, SemanticExecutionError> {
    match value {
        Some(Value::String(text))
            if (empty || !text.is_empty())
                && text.len() <= contract::IDENTITY_CHARACTERS
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) =>
        {
            Ok(text)
        }
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

fn collection(payload: &Map<String, Value>) -> Result<&str, SemanticExecutionError> {
    let value = required_text(payload, "collection", 32)?;
    if !contract::COLLECTIONS.contains(&value) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(value)
}

fn revision(payload: &Map<String, Value>, field: &str) -> Result<u64, SemanticExecutionError> {
    payload
        .get(field)
        .and_then(Value::as_u64)
        .filter(|value| *value <= contract::MAXIMUM_REVISION as u64)
        .ok_or(SemanticExecutionError::InvalidPayload)
}

fn document(value: Option<&Value>, maximum: usize) -> Result<Vec<u8>, SemanticExecutionError> {
    let value = value
        .filter(|value| value.is_object())
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let encoded = canonical_json(value)?;
    if encoded.len() > maximum {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(encoded)
}

fn list_step(
    payload: &Map<String, Value>,
    tenant: u64,
    owner: u64,
    namespace: &str,
    prefix: &str,
    include_value: bool,
) -> Result<TransactionIrStep, SemanticExecutionError> {
    let limit = match payload.get("limit") {
        None => contract::PAGE_ROWS,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| (1..=contract::PAGE_ROWS).contains(value))
            .ok_or(SemanticExecutionError::InvalidPayload)?,
    };
    let after = match payload.get("after_key") {
        None => "",
        Some(Value::String(value))
            if value.len() <= 512
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
                && (value.is_empty() || value.starts_with(prefix)) =>
        {
            value
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let reverse = match payload.get("reverse") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let (mut start, mut end) = EntityKey::prefix_range(
        tenant,
        owner,
        RECORD_DOCUMENT_NAMESPACE,
        &record_composite_key(namespace, prefix)?,
    )
    .map_err(map_storage_error)?;
    if !after.is_empty() {
        let boundary = record_key(tenant, owner, namespace, after)?
            .exact_range()
            .map_err(map_storage_error)?;
        if reverse {
            end = boundary.0;
        } else {
            start = boundary.1;
        }
    }
    Ok(TransactionIrStep::VersionedDocumentList {
        start,
        end,
        namespace: namespace.to_owned(),
        limit,
        reverse,
        include_value,
        updated_at_gte: None,
        updated_at_lt: None,
        slot: 0,
    })
}

pub(super) fn compile(
    admitted: AdmittedRequest<'_>,
    now: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner = positive_identity(&payload, "user_id")?;
    if owner != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if owner > i64::MAX as u64 {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let tenant = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let mut steps = Vec::new();
    let mut missing = b"null".to_vec();
    if admitted.operation.name == "project.dispatch.projects" {
        steps.push(list_step(
            &payload,
            tenant,
            owner,
            contract::HEADS,
            &format!("{owner}:"),
            true,
        )?);
        missing = b"[]".to_vec();
    } else {
        let project = required_text(&payload, "project_path", contract::PROJECT_PATH_CHARACTERS)?;
        if project.trim().is_empty() || project.contains('\0') {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let project_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
        match admitted.operation.name {
            "project.dispatch.get" => {
                let id = identity(payload.get("id"), false)?;
                let (namespace, logical_key) =
                    if payload.get("collection").and_then(Value::as_str) == Some("head") {
                        if id != "root" {
                            return Err(SemanticExecutionError::InvalidPayload);
                        }
                        (contract::HEADS, project_key)
                    } else {
                        (
                            contract::DOCUMENTS,
                            format!("{project_key}:{}:{id}", collection(&payload)?),
                        )
                    };
                steps.push(TransactionIrStep::VersionedDocumentGet {
                    key: record_key(tenant, owner, namespace, &logical_key)?,
                    namespace: namespace.to_owned(),
                    logical_key,
                    slot: 0,
                });
            }
            "project.dispatch.list" => {
                let collection = collection(&payload)?;
                let prefix = match payload.get("prefix") {
                    None => "",
                    value => identity(value, true)?,
                };
                let include_value = match payload.get("include_value") {
                    None => collection == "indexes",
                    Some(Value::Bool(flag)) => *flag,
                    Some(_) => return Err(SemanticExecutionError::InvalidPayload),
                };
                steps.push(list_step(
                    &payload,
                    tenant,
                    owner,
                    contract::DOCUMENTS,
                    &format!("{project_key}:{collection}:{prefix}"),
                    include_value,
                )?);
                missing = b"[]".to_vec();
            }
            "project.dispatch.commit" if payload.contains_key("legacy_cutover") => {
                if payload.len() != 3 || payload["legacy_cutover"] != true {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                steps.push(TransactionIrStep::ProjectDispatchCutover {
                    project: project.to_owned(),
                    committed_at_ms: now,
                    slot: 0,
                });
            }
            "project.dispatch.commit"
                if payload.contains_key(tofu_contracts::project_file_grant::FIELD) =>
            {
                let effect: tofu_contracts::project_file_grant::FileGrantEffect =
                    serde_json::from_value(
                        payload[tofu_contracts::project_file_grant::FIELD].clone(),
                    )
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                if payload.len() != 3 || !effect.valid() {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                steps.push(TransactionIrStep::ProjectFileGrantEffect {
                    project: project.to_owned(),
                    effect,
                    committed_at_ms: now,
                    slot: 0,
                });
            }
            "project.dispatch.commit"
                if payload.contains_key(tofu_contracts::project_model_settlement::FIELD) =>
            {
                let value = &payload[tofu_contracts::project_model_settlement::FIELD];
                let settlement: tofu_contracts::project_model_settlement::ModelSettlement =
                    serde_json::from_value(value.clone())
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                if payload.len() != 3 || !settlement.valid() {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                steps.push(TransactionIrStep::ProjectModelSettlement {
                    project: project.to_owned(),
                    settlement,
                    committed_at_ms: now,
                    slot: 0,
                });
            }
            "project.dispatch.commit" => {
                let changes = payload
                    .get("changes")
                    .and_then(Value::as_array)
                    .filter(|rows| rows.len() <= contract::COMMIT_CHANGES)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                // Without expected_revision and head, a document commit updates
                // existing evidence under each document's own CAS and leaves the
                // project head (and every walk it witnesses) untouched.
                let headless = match (
                    payload.contains_key("expected_revision"),
                    payload.contains_key("head"),
                ) {
                    (false, false) if !changes.is_empty() => true,
                    (true, true) => false,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                let verify_linked_rework = match payload.get("verify_linked_rework") {
                    None => false,
                    Some(Value::Bool(true)) if !headless => true,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                if payload.contains_key("coordination_binding_version") {
                    use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE as namespace;
                    let version = revision(&payload, "coordination_binding_version")?;
                    if headless || version == 0 {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    steps.push(TransactionIrStep::VersionedDocumentRequireVersion {
                        key: record_key(tenant, owner, namespace, &project_key)?,
                        namespace: namespace.to_owned(),
                        logical_key: project_key.clone(),
                        version,
                    });
                }
                if payload.contains_key(tofu_contracts::coordinator_deadline::DUE_WITNESS) {
                    let proposal =
                        tofu_contracts::coordinator_deadline::ProposedWake::from_dispatch(
                            &payload,
                            owner,
                            project,
                            |value| format!("{:x}", Sha256::digest(value)),
                        )
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    steps.push(TransactionIrStep::VerifyCoordinatorDueWitness {
                        proposal,
                        observed_at_ms: now.max(1),
                    });
                }
                let mut linked_rework_rows = 0;
                if let Some(witnesses) = payload.get("turn_witnesses") {
                    let witnesses = witnesses
                        .as_array()
                        .filter(|rows| rows.len() <= contract::COMMIT_CHANGES)
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    let mut seen_turns = BTreeSet::new();
                    for (index, witness) in witnesses.iter().enumerate() {
                        let row = witness
                            .as_object()
                            .filter(|row| row.len() == 5)
                            .ok_or(SemanticExecutionError::InvalidPayload)?;
                        let conversation_id = identity(row.get("conversation_id"), false)?;
                        let turn_id = identity(row.get("turn_id"), false)?;
                        if !seen_turns.insert((conversation_id, turn_id)) {
                            return Err(SemanticExecutionError::InvalidPayload);
                        }
                        steps.push(TransactionIrStep::TurnGet {
                            conversation_id: conversation_id.to_owned(),
                            turn_id: turn_id.to_owned(),
                            include_projection: false,
                            content_preview_chars: None,
                            expected: Some((
                                revision(row, "projection_revision")?,
                                identity(row.get("attempt_id"), true)?.to_owned(),
                                identity(row.get("status"), false)?.to_owned(),
                            )),
                            slot: changes.len() * 2 + index + 1,
                        });
                    }
                }
                let mut size = 0;
                if !headless {
                    let expected = revision(&payload, "expected_revision")?;
                    let head_state = payload
                        .get("head")
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    size = document(Some(head_state), contract::HEAD_BYTES)?.len();
                    let head = json!({"format": contract::FORMAT, "owner": owner,
                        "projectPath": project, "state": head_state});
                    steps.push(TransactionIrStep::VersionedDocumentPut {
                        key: record_key(tenant, owner, contract::HEADS, &project_key)?,
                        namespace: contract::HEADS.to_owned(),
                        logical_key: project_key.clone(),
                        value_json: canonical_json(&head)?,
                        expected_version: Some(expected),
                        updated_at_ms: now,
                        slot: 0,
                    });
                }
                let first_slot = usize::from(!headless);
                let mut seen = BTreeSet::new();
                for (index, change) in changes.iter().enumerate() {
                    let change = change
                        .as_object()
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    let collection = collection(change)?;
                    let id = identity(change.get("id"), false)?;
                    let logical_key = format!("{project_key}:{collection}:{id}");
                    if verify_linked_rework
                        && collection == "assignments"
                        && change.get("expected_version").and_then(Value::as_u64) == Some(0)
                    {
                        let assignment = &change.get("value").unwrap_or(&Value::Null)["record"];
                        if !assignment["request"]["reworkOf"].is_null() {
                            steps.push(TransactionIrStep::VerifyProjectLinkedRework {
                                project: project.to_owned(),
                                assignment: assignment.clone(),
                            });
                            linked_rework_rows += 1;
                        }
                    }
                    if !seen.insert(logical_key.clone()) {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    let expected = revision(change, "expected_version")?;
                    if headless && (expected == 0 || collection == "indexes") {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    let deleting = change.get("delete") == Some(&Value::Bool(true));
                    let value_json = if deleting {
                        if headless || collection != "indexes" || change.contains_key("value") {
                            return Err(SemanticExecutionError::InvalidPayload);
                        }
                        // CAS an ephemeral empty object before deleting to fence
                        // absent + nonzero expected versions too. Both changes
                        // are invisible until the enclosing transaction commits.
                        b"{}".to_vec()
                    } else {
                        if change.contains_key("delete") {
                            return Err(SemanticExecutionError::InvalidPayload);
                        }
                        let bytes = document(
                            change.get("value"),
                            if collection == "indexes" {
                                contract::INDEX_BYTES
                            } else {
                                contract::DOCUMENT_BYTES
                            },
                        )?;
                        size += bytes.len();
                        bytes
                    };
                    if size > contract::COMMIT_BYTES {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    let key = record_key(tenant, owner, contract::DOCUMENTS, &logical_key)?;
                    steps.push(TransactionIrStep::VersionedDocumentPut {
                        key: key.clone(),
                        namespace: contract::DOCUMENTS.to_owned(),
                        logical_key: logical_key.clone(),
                        value_json,
                        expected_version: Some(expected),
                        updated_at_ms: now,
                        slot: index + first_slot,
                    });
                    if deleting {
                        steps.push(TransactionIrStep::VersionedDocumentDelete {
                            key,
                            namespace: contract::DOCUMENTS.to_owned(),
                            logical_key,
                            expected_version: Some(expected + 1),
                            expected_value_json: None,
                            slot: changes.len() + index + 1,
                        });
                    }
                }
                if verify_linked_rework && linked_rework_rows == 0 {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
            }
            _ => return Err(SemanticExecutionError::UnsupportedOperation),
        }
    }
    let effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| command_effects(admitted, &payload, now))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id: tenant,
        owner_user_id: owner,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result: TransactionIrResult::SlotOrLiteral { slot: 0, missing },
        command_effects: effects,
    })
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    /// Contract drift gate: the checked-in generated collection whitelist must
    /// be exactly the collections declared by
    /// `contracts/project_dispatch_storage_v2.json` in the same order. A
    /// contract edit that is not mirrored into the generated module (or the
    /// reverse) fails here instead of silently rejecting valid collections at
    /// runtime.
    #[test]
    fn generated_collections_match_the_dispatch_storage_contract() {
        const CONTRACT: &str = include_str!("../../../contracts/project_dispatch_storage_v2.json");
        let parsed: Value = serde_json::from_str(CONTRACT).expect("contract JSON parses");
        let declared: Vec<&str> = parsed["collections"]
            .as_array()
            .expect("contract declares a collections array")
            .iter()
            .map(|value| value.as_str().expect("collection names are strings"))
            .collect();
        assert_eq!(
            contract::COLLECTIONS,
            declared.as_slice(),
            "generated project dispatch collection whitelist drifted from the storage contract"
        );
    }

    /// The five autonomy collections must carry a machine-readable key rule, so
    /// an id format cannot drift silently from the contract.
    #[test]
    fn autonomy_collections_declare_their_primary_key_format() {
        const CONTRACT: &str = include_str!("../../../contracts/project_dispatch_storage_v2.json");
        let parsed: Value = serde_json::from_str(CONTRACT).expect("contract JSON parses");
        let keys = parsed["collectionKeys"]
            .as_object()
            .expect("contract declares collectionKeys");
        for collection in [
            "scoped_directives",
            "dag_revisions",
            "task_nodes",
            "decisions",
            "decision_memos",
        ] {
            assert!(
                contract::COLLECTIONS.contains(&collection),
                "{collection} must be in the collection whitelist"
            );
            let rule = keys
                .get(collection)
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("{collection} must declare its key rule"));
            assert!(
                rule.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty()),
                "{collection} key id is required"
            );
            assert!(
                rule.get("format")
                    .and_then(Value::as_str)
                    .is_some_and(|f| !f.is_empty()),
                "{collection} key format is required"
            );
        }
        let decision_format = keys["decisions"]["format"].as_str().unwrap();
        assert!(decision_format.starts_with("dec:<32 lowercase hex>"));
        let memo_format = keys["decision_memos"]["format"].as_str().unwrap();
        assert!(memo_format.starts_with("memo:<24 lowercase hex>"));
        let revision_format = keys["dag_revisions"]["format"].as_str().unwrap();
        assert!(revision_format.starts_with("rev:<dag_revision as 8 decimal digits>"));
    }

    #[test]
    fn project_dispatch_list_include_value_matches_list_plus_get_and_preserves_defaults() {
        use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
        use crate::semantic::{admit_request, AuthenticatedScope};

        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let owner_id = 11u64;
        let project = "/work/dispatch-parity";

        let call = |database: &mut AuthorityDatabase,
                    operation: &str,
                    payload: Value,
                    command_id: Option<&str>|
         -> Result<Value, SemanticExecutionError> {
            let req = Request {
                correlation_id: [5; 16],
                deadline_unix_ms: 10_000_000_000,
                owner_id,
                tenant_id: Some(7),
                command_id: command_id.map(str::to_owned),
                schema_id: STORAGE_SCHEMA_VERSION,
                operation: operation.to_owned(),
                payload: serde_json::to_vec(&payload).unwrap(),
            };
            let negotiated = NegotiatedProtocol {
                protocol_version: PROTOCOL_VERSION,
                schema_id: STORAGE_SCHEMA_VERSION,
            };
            let scope = AuthenticatedScope {
                owner_id,
                tenant_id: Some(7),
            };
            let admitted = admit_request(&req, negotiated, scope, 2_000).unwrap();
            let bytes = execute_admitted_request(database, admitted, 2_000)?;
            serde_json::from_slice(&bytes)
                .map_err(|_| SemanticExecutionError::Integrity("invalid json response".to_owned()))
        };

        call(
            &mut database,
            "project.dispatch.commit",
            json!({
                "user_id": owner_id,
                "project_path": project,
                "expected_revision": 0,
                "head": {"format": "tofu.project-dispatch-storage/v2", "owner": owner_id, "projectPath": project, "state": {}},
                "changes": [
                    {"collection": "task_nodes", "id": "node-a", "expected_version": 0, "value": {"nodeId": "node-a", "title": "A"}},
                    {"collection": "task_nodes", "id": "node-b", "expected_version": 0, "value": {"nodeId": "node-b", "title": "B"}},
                    {"collection": "decisions", "id": "dec:01", "expected_version": 0, "value": {"decisionId": "dec:01", "title": "Confirm"}},
                    {"collection": "indexes", "id": "assignments:order:001", "expected_version": 0, "value": {"id": "asgn-1"}}
                ]
            }),
            Some("seed-list-parity"),
        )
        .unwrap();

        // Default omitted `include_value`: false for non-indexes, true for indexes.
        let default_nodes = call(
            &mut database,
            "project.dispatch.list",
            json!({"user_id": owner_id, "project_path": project, "collection": "task_nodes"}),
            None,
        )
        .unwrap();
        let default_nodes = default_nodes.as_array().unwrap();
        assert_eq!(default_nodes.len(), 2);
        assert!(default_nodes.iter().all(|row| row.get("value").is_none()));

        let default_indexes = call(
            &mut database,
            "project.dispatch.list",
            json!({"user_id": owner_id, "project_path": project, "collection": "indexes"}),
            None,
        )
        .unwrap();
        let default_indexes = default_indexes.as_array().unwrap();
        assert_eq!(default_indexes.len(), 1);
        assert_eq!(default_indexes[0]["value"], json!({"id": "asgn-1"}));

        // Explicit `include_value: false` overrides indexes default.
        let header_only_indexes = call(
            &mut database,
            "project.dispatch.list",
            json!({
                "user_id": owner_id,
                "project_path": project,
                "collection": "indexes",
                "include_value": false
            }),
            None,
        )
        .unwrap();
        assert!(header_only_indexes[0].get("value").is_none());

        // Explicit `include_value: true` returns byte-identical documents to list + get.
        for (col, ids) in [
            ("task_nodes", vec!["node-a", "node-b"]),
            ("decisions", vec!["dec:01"]),
        ] {
            let listed = call(
                &mut database,
                "project.dispatch.list",
                json!({
                    "user_id": owner_id,
                    "project_path": project,
                    "collection": col,
                    "include_value": true
                }),
                None,
            )
            .unwrap();
            let rows = listed.as_array().unwrap();
            assert_eq!(rows.len(), ids.len());
            for (row, id) in rows.iter().zip(ids.iter()) {
                let got = call(
                    &mut database,
                    "project.dispatch.get",
                    json!({
                        "user_id": owner_id,
                        "project_path": project,
                        "collection": col,
                        "id": id
                    }),
                    None,
                )
                .unwrap();
                assert_eq!(row["value"], got["value"]);
                assert_eq!(row["version"], got["version"]);
                assert_eq!(row["updated_at_ms"], got["updated_at_ms"]);
            }
        }

        // Non-boolean `include_value` is rejected with database_protocol_error.
        let invalid = call(
            &mut database,
            "project.dispatch.list",
            json!({
                "user_id": owner_id,
                "project_path": project,
                "collection": "task_nodes",
                "include_value": "true"
            }),
            None,
        );
        assert_eq!(invalid.unwrap_err().code(), "database_protocol_error");
    }
}
