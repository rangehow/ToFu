//! Bind an owned file grant to a real checkout and the resident Turn ports.

use super::*;
use crate::engine::{
    ports::{ProviderPort, ProviderRequest, StreamItem, ToolPort},
    types::{EffectClass, ProviderOutcome, ToolCall, ToolRun},
};
use tofu_contracts::project_dispatch::{queue_grant_matches, DispatchDocument};
use tofu_contracts::project_file_grant::{
    Effect, FileGrantEffect, FileGrantLimits, ToolSettlement, FIELD, MARKER,
};
use tofu_contracts::project_model_settlement::{ModelSettlement, WorkerClaim as SettlementClaim};
use tofu_project::{
    dispatch_core::{scope_relative_allowed, scope_validate_profile_rules},
    error::ProjectError,
    git_lanes_engine::{
        create_assignment_writer, integration_project_root, integration_writer, managed_references,
        prepare_integration_checkpoint, prepare_managed_folder, ManagedFolderOptions,
        ManagedReferences,
    },
};

pub(super) struct FileWorker<'a> {
    ctx: &'a ServeContext,
    task: &'a str,
    attempt: &'a str,
    turn: &'a str,
    conversation: &'a str,
    claim: &'a WorkerClaim,
    project: &'a str,
    assignment: &'a str,
    admission: &'a Value,
    profile: Value,
    brief: String,
    limits: FileGrantLimits,
    checkout: PathBuf,
    references: Option<ManagedReferences>,
    safe_work: String,
    tools: Mutex<HashSet<String>>,
}

impl<'a> FileWorker<'a> {
    pub(super) fn bind(
        ctx: &'a ServeContext,
        identity: &'a StorageIdentity,
        claim: &'a WorkerClaim,
        config: &'a Value,
    ) -> Result<Self, String> {
        let admission = &config[PROJECT_DISPATCH_ADMISSION_KEY];
        let text = |key: &str| {
            admission[key]
                .as_str()
                .ok_or("Project file grant identity is missing")
        };
        let project = text("projectPath")?;
        let assignment = text("assignmentId")?;
        let row = read_grant(ctx, project, assignment)?;
        let request = &row["request"];
        let limits =
            FileGrantLimits::from_request(request).ok_or("Invalid project file grant limits")?;
        let profile = &request["profile"];
        scope_validate_profile_rules(profile).map_err(|error| error.to_string())?;
        if admission["owner"] != ctx.owner_user_id
            || !admission["tenant"].is_null()
            || request["projectPath"] != project
            || request["recipientId"] != identity.conversation_id
            || row["execution"]["attemptId"] != identity.attempt_id
            || row["execution"]["turnId"] != identity.turn_id
            || config[MARKER] != digest(request.to_string())
            || config["executionLimits"] != json!(limits)
        {
            return Err("Project file grant differs from its accepted Attempt".into());
        }
        let root = Path::new(project);
        if root.canonicalize().map_err(|error| error.to_string())? != root
            || integration_project_root(root).is_ok_and(|top| top != root)
        {
            return Err("Project file grant requires the canonical Git checkout".into());
        }
        let safe_work = format!("assignment-{}", digest(&identity.task_id));
        let mut worker = Self {
            ctx,
            task: &identity.task_id,
            attempt: &identity.attempt_id,
            turn: &identity.turn_id,
            conversation: &identity.conversation_id,
            claim,
            project,
            assignment,
            admission,
            profile: profile.clone(),
            brief: request["brief"]
                .as_str()
                .ok_or("Project file brief is missing")?
                .to_owned(),
            limits,
            checkout: PathBuf::new(),
            references: None,
            safe_work,
            tools: Mutex::new(HashSet::new()),
        };
        let mut workspace = worker.workspace()?;
        if workspace.is_null() {
            worker.check_workspace_admission(&row)?;
            let options = ManagedFolderOptions {
                apply: true,
                ..Default::default()
            };
            prepare_managed_folder(root, &options, || {
                let current =
                    read_grant(ctx, project, assignment).map_err(ProjectError::runtime)?;
                worker
                    .check_workspace_admission(&current)
                    .map_err(ProjectError::aborted)
            })
            .map_err(|error| error.to_json_string())?;
            let current = read_grant(ctx, project, assignment)?;
            worker.check_workspace_admission(&current)?;
            let writer = create_assignment_writer(
                root,
                &ctx.data_root.join("integration-workspaces"),
                ctx.owner_user_id as i64,
                &worker.safe_work,
            )
            .map_err(|error| error.to_string())?;
            let mut body = worker.workspace_key();
            let origin = json!({(PROJECT_DISPATCH_ADMISSION_KEY):admission,(MARKER):config[MARKER],"conversationId":identity.conversation_id,
                "delivery":{"state":"working","executorTaskId":identity.task_id}});
            body.extend(json!({"title":"File assignment","workspace_path":writer.checkout,"base_sha":writer.base,
                "origin_json":origin.to_string(),"managed":true,"require_absent":true,"now":now_unix_ms() as f64 / 1000.0})
                .as_object().expect("writer payload").clone());
            let result = ctx.client.command(
                "integration.workspace.register",
                Some(&body),
                Some(&format!("project-file-workspace:{}", worker.safe_work)),
                None,
            );
            workspace = worker.workspace()?;
            if workspace["workspace_path"] != json!(writer.checkout)
                || workspace["base_sha"] != writer.base
                || (!result.is_ok_and(|receipt| receipt["ok"] == true)
                    && !worker.matches_workspace(&workspace))
            {
                return Err("The file workspace registration was not confirmed".into());
            }
            writer.confirm().map_err(|error| error.to_string())?;
        }
        if worker.checkpoint_is_complete(&workspace) {
            return Ok(worker);
        }
        if !worker.matches_workspace(&workspace) {
            return Err("Project file workspace escaped its grant".into());
        }
        let checkout = Path::new(
            workspace["workspace_path"]
                .as_str()
                .ok_or("Project file workspace path is missing")?,
        );
        let git = integration_writer(root, checkout).map_err(|error| error.to_string())?;
        if git.checkout != checkout || workspace["base_sha"] != git.head {
            return Err("Project file workspace base changed".into());
        }
        worker.references = managed_references(root).map_err(|error| error.to_string())?;
        worker.checkout = git.checkout;
        Ok(worker)
    }

    pub(super) fn specs(&self) -> Vec<Value> {
        self.profile["tools"]
            .as_array()
            .expect("checked tool list")
            .iter()
            .filter_map(Value::as_str)
            .map(crate::engine::tools::project_files::specification)
            .collect()
    }

    pub(super) fn brief(&self) -> &str {
        &self.brief
    }

    fn workspace_key(&self) -> Map<String, Value> {
        object(
            json!({"user_id":self.ctx.owner_user_id,"project_root":self.project,"task_id":self.task}),
        )
    }

    fn workspace(&self) -> Result<Value, String> {
        self.ctx
            .client
            .query(
                "integration.workspace.get",
                Some(&self.workspace_key()),
                None,
                None,
            )
            .map_err(|error| error.message)
    }

    fn owns_workspace(&self, row: &Value) -> bool {
        row["project_root"] == self.project
            && row["user_id"] == self.ctx.owner_user_id
            && row["task_id"] == self.task
            && row["origin"][PROJECT_DISPATCH_ADMISSION_KEY] == *self.admission
    }

    fn matches_workspace(&self, row: &Value) -> bool {
        self.owns_workspace(row)
            && matches!(row["state"].as_str(), Some("running" | "checkpointed"))
    }

    fn checkpoint_is_complete(&self, row: &Value) -> bool {
        let delivery = &row["origin"]["delivery"];
        self.owns_workspace(row)
            && row["checkpoint_sha"]
                .as_str()
                .is_some_and(|sha| !sha.is_empty())
            && delivery["taskOutcome"] == "completed"
            && delivery["executorTaskId"] == self.task
            && delivery["checkpointSha"] == row["checkpoint_sha"]
    }

    fn check_claim(&self) -> Result<(), String> {
        if !verify_worker_claim_state(&self.ctx.client, self.task, self.claim, now_unix_ms())
            .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            return Err("Project file worker claim is no longer active".into());
        }
        Ok(())
    }

    fn check_workspace_admission(&self, row: &Value) -> Result<(), String> {
        self.check_claim()?;
        if !queue_grant_matches(&row["grant"], self.admission, false)
            || now_unix_ms() as f64 / 1000.0 >= self.limits.deadline
        {
            return Err("Project file grant is no longer active".into());
        }
        Ok(())
    }

    fn check_live(&self) -> Result<(), String> {
        self.check_claim()?;
        let row = read_grant(self.ctx, self.project, self.assignment)?;
        let workspace = self.workspace()?;
        if !queue_grant_matches(&row["grant"], self.admission, false)
            || !self.matches_workspace(&workspace)
            || workspace["workspace_path"] != json!(self.checkout)
            || now_unix_ms() as f64 / 1000.0 >= self.limits.deadline
        {
            return Err("Project file grant changed".into());
        }
        Ok(())
    }

    fn worker_claim(&self) -> SettlementClaim {
        SettlementClaim {
            worker_id: self.claim.worker_id.clone(),
            fencing_token: self.claim.fencing_token,
        }
    }

    fn effect(&self, effect: Effect, key: &str) -> Result<Value, String> {
        let request = json!({"user_id":self.ctx.owner_user_id,"project_path":self.project,(FIELD):FileGrantEffect {
            assignment_id:self.assignment.into(),conversation_id:self.conversation.into(),turn_id:self.turn.into(),
            attempt_id:self.attempt.into(),task_id:self.task.into(),worker_claim:self.worker_claim(),effect,
        }});
        let result = self
            .ctx
            .client
            .command(
                "project.dispatch.commit",
                request.as_object(),
                Some(&format!(
                    "project-file-effect:{}:{}:{}",
                    self.safe_work,
                    self.claim.fencing_token,
                    digest(key)
                )),
                None,
            )
            .map_err(|error| error.message)?;
        if result["ok"] != true || result["receipt"].is_null() {
            return Err("The project file effect was not acknowledged".into());
        }
        Ok(result["receipt"].clone())
    }

    fn settle_model(
        &self,
        intent: Value,
        used_tokens: Option<u64>,
        ordinal: u32,
    ) -> Result<(), String> {
        let request = json!({"user_id":self.ctx.owner_user_id,"project_path":self.project,
            (tofu_contracts::project_model_settlement::FIELD):ModelSettlement {
               assignment_id:self.assignment.into(),conversation_id:self.conversation.into(),turn_id:self.turn.into(),
               attempt_id:self.attempt.into(),task_id:self.task.into(),worker_claim:self.worker_claim(),intent,used_tokens,
        }});
        let result = self
            .ctx
            .client
            .command(
                "project.dispatch.commit",
                request.as_object(),
                Some(&format!(
                    "project-file-model-settle:{}:{ordinal}",
                    self.safe_work
                )),
                None,
            )
            .map_err(|error| error.message)?;
        if result["ok"] == true {
            Ok(())
        } else {
            Err("The project file model usage was not acknowledged".into())
        }
    }

    pub(super) fn checkpoint(&self) -> Result<(), String> {
        if !verify_worker_claim_state(&self.ctx.client, self.task, self.claim, now_unix_ms())
            .is_ok_and(|state| state["ok"] == true)
        {
            return Err("Project file checkpoint lost its worker claim".into());
        }
        let row = self.workspace()?;
        if self.checkpoint_is_complete(&row) {
            return Ok(());
        }
        if !self.matches_workspace(&row) {
            return Err("Project file workspace changed before delivery".into());
        }
        let paths = self.profile["writePaths"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let pin = prepare_integration_checkpoint(
            Path::new(self.project),
            &row,
            &self.safe_work,
            |changed| {
                if changed.iter().all(|name| {
                    scope_relative_allowed(&json!(name), paths, false)
                        && self
                            .references
                            .as_ref()
                            .is_none_or(|references| !references.overlaps_mutation(Path::new(name)))
                }) {
                    Ok(())
                } else {
                    Err(tofu_project::error::ProjectError::value(
                        "The checkpoint exceeds the project file grant",
                    ))
                }
            },
        )
        .map_err(|error| error.to_string())?;
        let mut body = self.workspace_key();
        let proof = tofu_contracts::project_file_completion::FileCompletion {
            worker_claim: self.worker_claim(),
            attempt_id: self.attempt.into(),
            conversation_id: self.conversation.into(),
            turn_id: self.turn.into(),
        };
        body.extend(object(json!({
            "checkpoint_sha":pin.checkpoint,"base_sha":pin.base,
            "workspace_witness":row,"now":now_unix_ms() as f64 / 1000.0,
            (tofu_contracts::project_file_completion::FIELD):proof,
        })));
        let saved = self.ctx.client.command(
            "integration.workspace.save_checkpoint",
            Some(&body),
            Some(&format!(
                "project-file-checkpoint:{}:{}:{}",
                self.safe_work, self.claim.fencing_token, pin.checkpoint
            )),
            None,
        );
        if saved.is_ok_and(|receipt| receipt["ok"] == true) {
            return Ok(());
        }
        let current = self.workspace()?;
        if self.checkpoint_is_complete(&current) && current["checkpoint_sha"] == pin.checkpoint {
            return Ok(());
        }
        Err("Project file checkpoint was not acknowledged".into())
    }
}

impl ToolPort for FileWorker<'_> {
    fn effect_class(&self, name: &str) -> EffectClass {
        if name == "read_files" {
            EffectClass::ReadOnly
        } else {
            EffectClass::Mutating
        }
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        {
            let mut calls = self.tools.lock().unwrap_or_else(|error| error.into_inner());
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: false };
            }
            if !calls.insert(call.id.clone()) {
                return ToolRun::RefusedBeforeEntry {
                    reason: "A project file call was already entered".into(),
                };
            }
        }
        let entered = self.effect(
            Effect::EnterTool {
                call_id: call.id.clone(),
                name: call.name.clone(),
            },
            &format!("enter:{}", call.id),
        );
        if let Err(reason) = entered {
            return ToolRun::RefusedBeforeEntry { reason };
        }
        let result = crate::engine::tools::project_files::run(
            call,
            &self.profile,
            &self.checkout,
            self.references.as_ref(),
            || self.check_live().map_err(io::Error::other),
            cancel,
        );
        let phase = match &result {
            ToolRun::RefusedBeforeEntry { .. } | ToolRun::Cancelled { entered: false } => {
                ToolSettlement::NotEntered
            }
            ToolRun::Finished { .. } => ToolSettlement::ExecutorReturned,
            _ => ToolSettlement::InterruptedEffectUnknown,
        };
        match self.effect(
            Effect::SettleTool {
                call_id: call.id.clone(),
                phase,
            },
            &format!("settle:{}", call.id),
        ) {
            Ok(_) => result,
            Err(detail) => ToolRun::LostAfterEntry { detail },
        }
    }
}

pub(super) struct FileProvider<'a> {
    pub provider: &'a ResidentStreamingProvider,
    pub worker: &'a FileWorker<'a>,
    last_round: Mutex<u32>,
}

impl<'a> FileProvider<'a> {
    pub(super) fn new(provider: &'a ResidentStreamingProvider, worker: &'a FileWorker<'a>) -> Self {
        Self {
            provider,
            worker,
            last_round: Mutex::new(0),
        }
    }
}

impl ProviderPort for FileProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let worker = self.worker;
        if let Err(detail) = worker.check_live() {
            return ProviderOutcome::Internal { detail };
        }
        let ordinal = request.round;
        let mut last = self
            .last_round
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if ordinal <= *last {
            return ProviderOutcome::Internal {
                detail: "A project file model round was already entered".into(),
            };
        }
        *last = ordinal;
        let intent = match worker.effect(
            Effect::ReserveModel {
                ordinal: ordinal.into(),
            },
            &format!("reserve:{ordinal}"),
        ) {
            Ok(intent) => intent,
            Err(detail) => return ProviderOutcome::Internal { detail },
        };
        let cap = intent["reserved_tokens"].as_u64().unwrap_or_default();
        let input = request
            .messages
            .iter()
            .map(|message| {
                message.content.len() as u64
                    + message
                        .tool_call_id
                        .as_ref()
                        .map_or(0, |id| id.len() as u64)
                    + message
                        .tool_calls
                        .iter()
                        .map(|call| (call.id.len() + call.name.len() + call.arguments.len()) as u64)
                        .sum::<u64>()
            })
            .sum::<u64>()
            + self.provider.tools.as_ref().map_or(0, |tools| {
                serde_json::to_vec(tools).map_or(0, |bytes| bytes.len() as u64)
            });
        let output_cap = cap.saturating_sub(input);
        let remaining = worker.limits.deadline - now_unix_ms() as f64 / 1000.0;
        let (outcome, used) = if output_cap == 0 || cancel.is_cancelled() || remaining <= 0.0 {
            (
                ProviderOutcome::Internal {
                    detail: "Project file request is outside its remaining budget or deadline"
                        .into(),
                },
                Some(0),
            )
        } else {
            thread::scope(|scope| {
                let (done, finished) = std::sync::mpsc::channel::<()>();
                let scheduled = cancel.clone();
                scope.spawn(move || {
                    if let Ok(wait) = Duration::try_from_secs_f64(remaining) {
                        if finished.recv_timeout(wait)
                            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        {
                            scheduled.cancel("project_dispatch_deadline");
                        }
                    }
                });
                let (outcome, attempts) = self
                    .provider
                    .stream_metered_chat_with_cap(request, on_item, cancel, output_cap);
                drop(done);
                let used = match &outcome {
                    ProviderOutcome::Completed { usage, .. } => usage["total_tokens"].as_u64(),
                    _ => (attempts == 0).then_some(0),
                };
                (outcome, used)
            })
        };
        if let Err(detail) = worker.settle_model(intent, used, ordinal) {
            return ProviderOutcome::Internal { detail };
        }
        if matches!(outcome, ProviderOutcome::Completed { .. })
            && used.is_none_or(|used| used > cap)
        {
            return ProviderOutcome::Internal {
                detail: "Project file model usage is unconfirmed or exceeded the grant".into(),
            };
        }
        outcome
    }
}

fn read_grant(ctx: &ServeContext, project: &str, id: &str) -> Result<Value, String> {
    let hashed = digest(id);
    let make = |key: &str| {
        (
            "project.dispatch.get".to_owned(),
            Some(object(json!({
                "user_id":ctx.owner_user_id,"project_path":project,"collection":"assignments","id":key,
            }))),
        )
    };
    let [direct, segmented] = ctx
        .client
        .query_many(&[make(id), make(&hashed)], None)
        .try_into()
        .map_err(|_| "Project file grant lookup was incomplete")?;
    DispatchDocument::resolve_envelopes(
        id,
        &hashed,
        direct.map_err(|error| error.message)?,
        segmented.map_err(|error| error.message)?,
    )
    .map_err(|error| format!("Invalid project file grant: {error:?}"))?
    .map(DispatchDocument::into_record)
    .ok_or("Project file grant is missing".into())
}

fn object(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("internal file worker payload")
        .clone()
}

fn digest(value: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(value.as_ref()))
}
