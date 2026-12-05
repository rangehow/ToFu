//! Public authorization of an immutable consultation or batch before Turn birth.

use super::*;
use tofu_contracts::project_dispatch::{CUTOVER_FORMAT, LEGACY_NAMESPACE, STORAGE_FORMAT};
use tofu_project::dispatch_repo_core::{
    repo_batch_assignment_id, repo_batch_identity, repo_batch_requests_derive,
    repo_command_identity,
};
use tofu_project::dispatch_repo_ext::{seg_build_changes, seg_validate_head};

// limits.casAttempts in contracts/project_dispatch_v1.schema.json.
pub(super) const CAS_ATTEMPTS: usize = 8;

fn text(value: &Value, limit: usize) -> bool {
    value.as_str().is_some_and(|value| {
        !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= limit
    })
}

fn fields(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|value| value.keys().all(|key| allowed.contains(&key.as_str())))
}

fn finite_budget(budget: &Value) -> bool {
    fields(budget, &["maxTokens", "maxModelRequests", "deadline"])
        && ["maxTokens", "maxModelRequests"].iter().all(|key| {
            budget[*key]
                .as_u64()
                .is_some_and(|value| (1..=i32::MAX as u64).contains(&value))
        })
        && budget["deadline"]
            .as_f64()
            .is_some_and(|value| value.is_finite() && value > 0.0)
}

fn check_request(row: &Value, text_dependencies: bool, linked_rework: bool) -> Result<(), Error> {
    let request = &row["request"];
    let source = &request["authorizationSource"];
    if !fields(
        source,
        &[
            "conversationId",
            "turnId",
            "projectionRevision",
            "steerId",
            "ownerDelegation",
            "guidanceId",
        ],
    ) || !text(&source["turnId"], 128)
        || source["conversationId"] != request["coordinatorId"]
        || source["projectionRevision"]
            .as_u64()
            .is_none_or(|revision| revision == 0)
        || !text(&request["coordinatorId"], 256)
        || !text(&request["recipientId"], 256)
        || request["recipientId"] == request["coordinatorId"]
        || !text(&request["model"], 256)
        || !text(&request["brief"], 65_536)
        || !finite_budget(&request["budget"])
    {
        return Err(Error::InvalidInput);
    }
    if !supported(row, text_dependencies, linked_rework)
        || request.get("delegationInputHash").is_some()
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

struct Proposal {
    command_id: String,
    manifest: Option<Value>,
    rows: Vec<Value>,
}

impl Proposal {
    fn new(
        dispatch: &Dispatch<'_>,
        request: Map<String, Value>,
        command: &str,
        batch: bool,
        auth: &AuthContext,
    ) -> Result<Self, Error> {
        if request["projectPath"] != dispatch.project {
            return Err(Error::InvalidInput);
        }
        let request = Value::Object(request);
        let key = dispatch.history_key();
        let (command_id, manifest, requests) = if batch {
            if !text(&request["objective"], 65_536)
                || !finite_budget(&request["budget"])
                || !request["workers"].as_array().is_some_and(|workers| {
                    workers.iter().all(|worker| {
                        fields(
                            worker,
                            &[
                                "recipientId",
                                "brief",
                                "model",
                                "budget",
                                "profile",
                                "dependencies",
                                "reworkOf",
                            ],
                        ) && text(&worker["brief"], 65_536)
                    })
                })
            {
                return Err(Error::InvalidInput);
            }
            let id = repo_batch_identity(LEGACY_NAMESPACE, &key, command)
                .map_err(|_| Error::InvalidInput)?;
            let children = repo_batch_requests_derive(&request).map_err(|_| Error::InvalidInput)?;
            let ids = (0..children.len())
                .map(|ordinal| {
                    repo_batch_assignment_id(&id, ordinal).map_err(|_| Error::InvalidInput)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let manifest = json!({"id":id,"request":request,"assignmentIds":ids});
            (
                id,
                Some(manifest),
                ids.into_iter().zip(children).collect::<Vec<_>>(),
            )
        } else {
            let id = repo_command_identity(LEGACY_NAMESPACE, &key, command)
                .map_err(|_| Error::InvalidInput)?;
            (id.clone(), None, vec![(id, request)])
        };
        let subject = if auth.account_user_id.is_empty() {
            format!("user:{}", dispatch.principal.owner)
        } else {
            auth.account_user_id.clone()
        };
        let rows = requests.into_iter().map(|(id, request)| {
            let row = json!({
                "id":id,"request":request,"execution":null,"review":null,"modelAttempts":[],
                "grant":{
                    "owner":dispatch.principal.owner,"tenant":dispatch.principal.tenant,"subject":subject,
                    "revision":1,"lifecycleVersion":1,"revoked":false,"createdAt":dispatch.now,
                },
            });
            check_request(&row, dispatch.text_dependencies, dispatch.linked_rework)?;
            Ok(row)
        }).collect::<Result<_, Error>>()?;
        Ok(Self {
            command_id,
            manifest,
            rows,
        })
    }

    async fn replay(&self, dispatch: &Dispatch<'_>) -> Result<bool, Error> {
        let mut uses_segmented_grants = false;
        if let Some(expected) = self.manifest.as_ref() {
            let Some(manifest) = dispatch
                .dispatch_document("batches", &self.command_id)
                .await?
            else {
                return Ok(false);
            };
            uses_segmented_grants = manifest.is_segmented();
            let actual = manifest.record();
            if actual["request"] != expected["request"]
                || actual["assignmentIds"] != expected["assignmentIds"]
            {
                return Err(Error::Refused(RetryRefusal::ManifestChanged));
            }
        }
        for row in &self.rows {
            let id = identity(&row["id"])?;
            let Some(stored) = dispatch.dispatch_document("assignments", id).await? else {
                return if self.manifest.is_none() {
                    Ok(false)
                } else {
                    Err(Error::Refused(RetryRefusal::InvalidRecord))
                };
            };
            uses_segmented_grants |= stored.is_segmented();
            let existing = stored.record();
            dispatch.require_owner(existing)?;
            if existing["request"] != row["request"] {
                return Err(Error::Refused(RetryRefusal::InvalidRecord));
            }
        }
        if uses_segmented_grants {
            let head = dispatch.document("head", "root").await?;
            if !segmented_ready(&head["value"]) {
                return Err(Error::Unsupported);
            }
        }
        Ok(true)
    }
}

impl Dispatch<'_> {
    pub(super) async fn grant_head(&self) -> Result<(u64, Value), Error> {
        let envelope = match self.document("head", "root").await {
            Ok(head) => head,
            Err(Error::Missing) => Value::Null,
            Err(error) => return Err(error),
        };
        let version = match envelope.is_null() {
            true => 0,
            false => envelope["version"]
                .as_u64()
                .filter(|version| *version > 0)
                .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?,
        };
        let mut state = envelope["value"]["state"].clone();
        if state.get("format").is_some() {
            seg_validate_head(
                &envelope,
                self.principal.owner,
                &self.project,
                STORAGE_FORMAT,
                CUTOVER_FORMAT,
            )
            .map_err(|_| Error::Refused(RetryRefusal::InvalidRecord))?;
            if state["phase"] != "ready" {
                return Err(Error::Unsupported);
            }
        } else {
            // A legacy snapshot remains the history authority until its cutover.
            if !self
                .record(LEGACY_NAMESPACE, &self.project)
                .await?
                .is_null()
            {
                return Err(Error::Unsupported);
            }
            if version == 0 {
                state = json!({});
            }
            let state = state
                .as_object_mut()
                .ok_or(Error::Refused(RetryRefusal::InvalidRecord))?;
            state.extend(object(json!({
                "format":CUTOVER_FORMAT,"phase":"ready","nextSequence":0,
                "counts":{"assignments":0,"batches":0,"coordinatorSettlements":0,"requestBudgets":0,"scopeChanges":0},
            })));
        }
        Ok((version, state))
    }

    async fn authorize_proposal(&self, proposal: &Proposal) -> Result<(), Error> {
        for _ in 0..CAS_ATTEMPTS {
            if proposal.replay(self).await? {
                return Ok(());
            }
            let (version, mut head) = self.grant_head().await?;
            let binding = self
                .record("project.coordination.binding.v1", &self.project)
                .await?;
            let mut rows = proposal.rows.clone();
            let mut source_witness = Value::Null;
            let mut verify_linked_rework = false;
            for row in &mut rows {
                row["grant"]["bindingRevision"] = binding["revision"].clone();
                let id = identity(&row["id"])?;
                let evidence = self
                    .candidate(id, row, 1, &binding)
                    .await?;
                plan_assignment_retry(
                    self.principal,
                    &self.project,
                    &evidence.witness(self, &binding),
                )
                .map_err(Error::Refused)?;
                if evidence
                    .dependencies
                    .iter()
                    .any(|entry| matches!(entry["status"].as_str(), Some("invalid" | "unknown")))
                {
                    return Err(Error::Refused(RetryRefusal::InvalidRecord));
                }
                if let Some(reference) = rework_reference(&row["request"], id)
                    .map_err(|_| Error::InvalidInput)?
                {
                    verify_linked_rework = true;
                    if !evidence.dependencies.iter().any(|state| {
                        &state["reference"] == reference && state["status"] == "ready"
                    }) {
                        return Err(Error::Refused(RetryRefusal::InvalidRecord));
                    }
                }
                source_witness = json!({
                    "conversation_id":evidence.source_turn["conversationId"],
                    "turn_id":evidence.source_turn["turnId"],
                    "attempt_id":evidence.source_turn["currentAttemptId"].as_str().unwrap_or(""),
                    "projection_revision":evidence.source_turn["projectionRevision"],
                    "status":evidence.source_turn["status"],
                });
            }
            if self
                .record("project.coordination.binding.v1", &self.project)
                .await?
                != binding
            {
                return Err(Error::Refused(RetryRefusal::BindingChanged));
            }
            let mut changes = Vec::new();
            for row in rows {
                changes.extend(append_document(&mut head, "assignments", row)?);
            }
            if let Some(manifest) = &proposal.manifest {
                changes.extend(append_document(&mut head, "batches", manifest.clone())?);
            }
            let mut payload = json!({
                "user_id":self.principal.owner,"project_path":self.project,"expected_revision":version,
                "head":head,"turn_witnesses":[source_witness],"changes":changes,
            });
            if verify_linked_rework {
                payload["verify_linked_rework"] = Value::Bool(true);
            }
            let digest = Sha256::digest(payload.to_string().as_bytes());
            match self
                .routes
                .command(
                    "project.dispatch.commit",
                    object(payload),
                    Some(format!("project-grant:{digest:x}")),
                )
                .await
            {
                Ok(receipt) if receipt["version"].as_u64() == version.checked_add(1) => {
                    return Ok(())
                }
                Ok(_) => return Err(Error::Refused(RetryRefusal::InvalidRecord)),
                Err(error) if error.http_status() == StatusCode::CONFLICT => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if proposal.replay(self).await? {
            return Ok(());
        }
        Err(Error::Refused(RetryRefusal::InvalidRecord))
    }
}

pub(super) fn append_document(head: &mut Value, field: &str, row: Value) -> Result<Vec<Value>, Error> {
    let increment = |number: &Value| {
        number
            .as_i64()
            .and_then(|number| number.checked_add(1))
            .ok_or(Error::Refused(RetryRefusal::InvalidRecord))
    };
    let sequence = increment(&head["nextSequence"])?;
    head["nextSequence"] = json!(sequence);
    head["counts"][field] = json!(increment(&head["counts"][field])?);
    Ok(seg_build_changes(field, &row, sequence, 0, true, &json!({})))
}

pub(super) fn request_command(headers: &HeaderMap) -> Result<&str, Error> {
    let mut commands = headers.get_all("idempotency-key").iter();
    let command = commands
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|command| !command.trim().is_empty() && command.chars().count() <= 256)
        .ok_or(Error::InvalidInput)?;
    if commands.next().is_some() {
        return Err(Error::InvalidInput);
    }
    Ok(command)
}

pub(in crate::routes::project_workspace) async fn authorize(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    auth: &AuthContext,
    input: Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let command = request_command(headers)?;
        let dispatch = available_context(routes, auth, &input).await?;
        if !dispatch.segmented_grants {
            return Err(Error::Unsupported);
        }
        let batch = path.ends_with("/batches");
        let proposal = Proposal::new(&dispatch, input, command, batch, auth)?;
        dispatch.ensure_legacy_cutover().await?;
        dispatch.authorize_proposal(&proposal).await?;
        if batch {
            dispatch.batch(&proposal.command_id).await
        } else {
            dispatch.assignment(&proposal.command_id).await
        }
    }
    .await;
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}
