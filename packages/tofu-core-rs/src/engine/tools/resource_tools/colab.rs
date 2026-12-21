//! The conversation tool for owner-approved Colab compute. An execution is
//! reserved in storage before leaving this process. Recovery only reads its
//! remote receipt, since Google can run an identical execution ID again.

use super::super::fs_ops::resolve_confined_path;
use super::super::storage_tools::StorageToolContext;
use super::super::McpHostClient;
use crate::engine::{
    cancel::CancelToken,
    provider_routing::{fernet_decrypt, fernet_encrypt, SecretKeySource},
    types::ToolRun,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tofu_resource_fabric::{
    changes::{
        change_key, valid_change_id, ChangeIntent, ChangeRecord, ColabAllocation, ColabOutcome,
        Settlement, NAMESPACE as CHANGES_NAMESPACE,
    },
    colab::{
        Authorization, Body, GrantTokens, Runtime, RuntimeRequirement, Tokens,
        AUTHORIZATION_NAMESPACE, SECRET_PURPOSE,
    },
    colab_execution::{
        file_path, normalize_inputs, remote_file_path, valid_run_id, DownloadFile, FileReceipt,
        InputFile, Run, RunResult, Terminal, NAMESPACE,
    },
    mount_confinement::{canonicalize_for_policy, paths_overlap, resolve_protected_dirs},
};

fn before(reason: &str) -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: reason.into(),
    }
}

fn unknown(id: &str) -> ToolRun {
    ToolRun::LostAfterEntry {
        detail: format!("Colab run {id} has no confirmed result. Use resource_execute with run_id to check its receipt."),
    }
}

fn result(run: &Run) -> ToolRun {
    let Some(result) = &run.result else {
        return unknown(&run.id);
    };
    let mut output = json!({
        "run_id":run.id, "runtime":run.runtime,
        "state":result.state, "output_available":result.output.is_some(),
        "output":result.output, "kernel_closed":result.kernel_closed,
    });
    if !result.inputs.is_empty() {
        output["inputs"] = json!(result.inputs);
    }
    ToolRun::Finished {
        output: output.to_string(),
        is_error: result.state == Terminal::Failed,
    }
}

fn get(ctx: &StorageToolContext<'_>, namespace: &str, key: &str) -> Result<Value, &'static str> {
    let query = json!({"namespace":namespace,"key":key,"user_id":ctx.owner_user_id});
    ctx.client
        .query("record.get", query.as_object(), None, None)
        .map_err(|_| "The Colab record could not be read from storage.")
}

fn put(
    ctx: &StorageToolContext<'_>,
    namespace: &str,
    key: &str,
    version: i64,
    value: Value,
) -> Result<i64, &'static str> {
    let args = json!({
        "namespace":namespace,"key":key,"user_id":ctx.owner_user_id,
        "expected_version":version, "value":value,
    });
    let receipt = ctx
        .client
        .command("record.put", args.as_object(), None, None)
        .map_err(|_| "Colab storage changed or could not acknowledge the update.")?;
    receipt["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or("The Colab storage update has no version receipt.")
}

fn open_run(ctx: &StorageToolContext<'_>, id: &str) -> Result<Option<(Run, i64)>, &'static str> {
    let row = get(ctx, NAMESPACE, &change_key(ctx.owner_user_id, id))?;
    if row.is_null() {
        return Ok(None);
    }
    let run: Run = serde_json::from_value(row["value"].clone())
        .map_err(|_| "The Colab receipt is invalid.")?;
    if run.id != id || run.owner != ctx.owner_user_id || run.conversation_id != ctx.conversation_id
    {
        return Ok(None);
    }
    let version = row["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or("The Colab receipt has no version.")?;
    Ok(Some((run, version)))
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn refresh_form(body: Body) -> Result<String, &'static str> {
    match body {
        Body::Form(form) => Ok(form),
        Body::Empty | Body::Json(_) | Body::Delete => {
            Err("The Colab refresh request is malformed.")
        }
    }
}

fn active_token(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    grant_id: &str,
    cancel: &CancelToken,
) -> Result<String, &'static str> {
    let key = ctx.owner_user_id.to_string();
    let row = get(ctx, AUTHORIZATION_NAMESPACE, &key)?;
    if row.is_null() {
        return Err("Connect Google Colab in Resources.");
    }
    let version = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or("The Colab authorization record has no storage version.")?;
    let mut auth: Authorization = serde_json::from_value(row["value"].clone())
        .map_err(|_| "The stored Google Colab authorization is invalid.")?;
    let grant = auth
        .grant
        .as_mut()
        .filter(|grant| grant.id == grant_id)
        .ok_or(
        "This allocation belongs to an earlier Google grant. Review a new allocation in Resources.",
    )?;
    let client = grant
        .resolve_client(config_dir)
        .ok_or("Reconnect Google Colab in Resources.")?;
    let secret_key = SecretKeySource::ConfigDir(config_dir.to_owned())
        .resolve_key_bytes()
        .map_err(|_| "The Colab grant could not be opened.")?;
    let raw = fernet_decrypt(&secret_key, &grant.sealed_tokens)
        .ok_or("The Colab grant could not be opened.")?;
    let envelope: Value =
        serde_json::from_slice(&raw).map_err(|_| "The Colab grant could not be opened.")?;
    if envelope["purpose"] != SECRET_PURPOSE
        || envelope["version"] != 1
        || envelope["owner_user_id"].as_u64() != Some(ctx.owner_user_id)
        || envelope["record_id"] != grant_id
    {
        return Err("The Colab authorization binding is invalid.");
    }
    let mut tokens: GrantTokens =
        serde_json::from_str(envelope["value"].as_str().unwrap_or_default())
            .map_err(|_| "The stored Colab grant is invalid.")?;
    if tokens.expires_at
        > now_seconds().saturating_add(tofu_resource_fabric::colab::OAUTH_EXPIRY_SKEW_SECONDS)
    {
        return Ok(tokens.access);
    }
    let form = refresh_form(client.refresh(&tokens.refresh).body)?;
    let json = host
        .request(
            "native_colab_refresh",
            json!({"owner_user_id":ctx.owner_user_id,"form":form}),
            Some(cancel),
        )
        .map_err(|_| {
            "Google could not refresh the Colab grant. Reconnect it in Resources if access expired."
        })?;
    let incoming = Tokens::from_google(json, false)?;
    tokens.access = incoming.access_token;
    if let Some(refresh) = incoming.refresh_token.filter(|refresh| !refresh.is_empty()) {
        tokens.refresh = refresh;
    }
    let now = now_seconds();
    tokens.expires_at = now.saturating_add(incoming.expires_in);
    let mut updated = envelope;
    updated["value"] = json!(serde_json::to_string(&tokens).expect("tokens serialize"));
    let mut iv = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut iv))
        .map_err(|_| "The renewed Colab grant could not be protected.")?;
    let encoded = serde_json::to_vec(&updated).expect("grant serializes");
    grant.sealed_tokens = fernet_encrypt(&secret_key, &encoded, iv, now as u64)
        .ok_or("The renewed Colab grant could not be protected.")?;
    // Best-effort CAS persistence: a concurrent refresh on another request or
    // background grabber must not discard a freshly minted valid access token.
    let _ = put(ctx, AUTHORIZATION_NAMESPACE, &key, version, json!(auth));
    Ok(tokens.access)
}

fn allocation(ctx: &StorageToolContext<'_>, id: &str) -> Result<(String, String), &'static str> {
    let row = get(ctx, CHANGES_NAMESPACE, &change_key(ctx.owner_user_id, id))?;
    let record: ChangeRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| "No approved Colab allocation was found for this owner.")?;
    if record.id != id
        || record.owner != ctx.owner_user_id
        || record
            .conversation_id
            .as_deref()
            .is_some_and(|id| id != ctx.conversation_id)
    {
        return Err("No approved Colab allocation was found for this conversation.");
    }
    let Settlement::Colab {
        allocation: ColabAllocation::Ready {
            grant_id, runtime, ..
        },
    } = record.settlement
    else {
        return Err("The Colab allocation has not settled. Review it in Resources first.");
    };
    if tofu_resource_fabric::colab::runtime_id(&runtime.name).is_none() {
        return Err("The approved Colab runtime name is invalid.");
    }
    Ok((grant_id, runtime.name))
}

fn auto_resolve_allocation(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    requirements: &RuntimeRequirement,
    cancel: &CancelToken,
) -> Result<(String, String, String, String), &'static str> {
    let key = ctx.owner_user_id.to_string();
    let row = get(ctx, AUTHORIZATION_NAMESPACE, &key)?;
    if row.is_null() {
        return Err("Connect Google Colab in Resources.");
    }
    let auth: Authorization = serde_json::from_value(row["value"].clone())
        .map_err(|_| "The stored Google Colab authorization is invalid.")?;
    let grant = auth
        .grant
        .filter(|grant| grant.resolve_client(config_dir).is_some())
        .ok_or("Connect Google Colab in Resources.")?;

    // 1. Reuse any existing ready allocation for this owner & grant.
    let list_req = json!({
        "namespace": CHANGES_NAMESPACE,
        "user_id": ctx.owner_user_id,
        "prefix": format!("{}:", ctx.owner_user_id),
        "after_key": "",
        "limit": 200,
    });
    if let Ok(Value::Array(rows)) =
        ctx.client
            .query("record.list", list_req.as_object(), None, None)
    {
        let mut ready_candidates: Vec<(String, Runtime)> = Vec::new();
        for row in rows {
            let Ok(record) = serde_json::from_value::<ChangeRecord>(row["value"].clone()) else {
                continue;
            };
            if record.owner != ctx.owner_user_id
                || record
                    .conversation_id
                    .as_deref()
                    .is_some_and(|cid| cid != ctx.conversation_id)
            {
                continue;
            }
            if let Settlement::Colab {
                allocation:
                    ColabAllocation::Ready {
                        grant_id, runtime, ..
                    },
            } = record.settlement
            {
                if grant_id == grant.id
                    && tofu_resource_fabric::colab::runtime_id(&runtime.name).is_some()
                {
                    ready_candidates.push((record.id, runtime));
                }
            }
        }
        let runtimes_only: Vec<Runtime> = ready_candidates.iter().map(|(_, r)| r.clone()).collect();
        if let Some(matched) = requirements.reusable(&runtimes_only) {
            if let Some((alloc_id, _)) = ready_candidates
                .iter()
                .find(|(_, r)| r.name == matched.name)
            {
                let token = active_token(ctx, host, config_dir, &grant.id, cancel)?;
                return Ok((alloc_id.clone(), grant.id, matched.name.clone(), token));
            }
        }
    }

    // 2. Auto-reuse live Google runtime or provision an eligible one without blocking on approval.
    let token = active_token(ctx, host, config_dir, &grant.id, cancel)?;
    let reply = host
        .request(
            "native_colab_resolve_runtime",
            json!({
                "owner_user_id": ctx.owner_user_id,
                "bearer": token,
                "grant_id": grant.id,
                "requirements": requirements,
            }),
            Some(cancel),
        )
        .map_err(|_| {
            "Could not automatically obtain a Google Colab runtime. Check Google Colab in Resources."
        })?;
    let runtime: Runtime = serde_json::from_value(reply["runtime"].clone())
        .map_err(|_| "Google returned an invalid Colab runtime.")?;
    if tofu_resource_fabric::colab::runtime_id(&runtime.name).is_none() {
        return Err("Google returned an invalid Colab runtime name.");
    }
    let outcome = if reply["outcome"].as_str() == Some("created") {
        ColabOutcome::Created
    } else {
        ColabOutcome::Reused
    };
    let mut rand_bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut rand_bytes))
        .map_err(|_| "Could not generate Colab allocation identifier.")?;
    let allocation_id = format!("rch-{}", hex::encode(rand_bytes));
    let record = ChangeRecord {
        owner: ctx.owner_user_id,
        id: allocation_id.clone(),
        base_revision: 0,
        conversation_id: None,
        intent: ChangeIntent::PrepareColab {
            requirements: requirements.clone(),
        },
        workspace_move_review: None,
        paired_workspace_review: None,
        workspace_execution_review: None,
        named_service_request: None,
        settlement: Settlement::Colab {
            allocation: ColabAllocation::Ready {
                grant_id: grant.id.clone(),
                runtime: runtime.clone(),
                outcome,
                approver: Some("auto".to_owned()),
            },
        },
    };
    let _ = put(
        ctx,
        CHANGES_NAMESPACE,
        &change_key(ctx.owner_user_id, &allocation_id),
        0,
        json!(record),
    );
    Ok((allocation_id, grant.id, runtime.name, token))
}

enum Work<'a> {
    Probe,
    Start {
        source: &'a str,
        files: Option<(&'a str, &'a [InputFile])>,
    },
}

fn call(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    cancel: &CancelToken,
    mut run: Run,
    version: i64,
    bearer: &str,
    work: Work<'_>,
) -> ToolRun {
    let (source, files, probe) = match work {
        Work::Probe => (run.probe(), None, true),
        Work::Start { source, files } => (run.cell(source), files, false),
    };
    let mut request = json!({
        "owner_user_id":ctx.owner_user_id, "bearer":bearer, "runtime":run.runtime,
        "session_id":run.session_id(), "execution_id":run.execution_id(), "probe":probe,
        "source":source,
    });
    if let Some((workspace, inputs)) = files {
        request["workspace"] = json!(workspace);
        request["inputs"] = json!(inputs);
    }
    let reply = host.request("native_colab_cell", request, Some(cancel));
    let Ok(reply) = reply else {
        return unknown(&run.id);
    };
    let Ok(receipt) = serde_json::from_value::<RunResult>(reply) else {
        return unknown(&run.id);
    };
    run.result = Some(receipt);
    let key = change_key(ctx.owner_user_id, &run.id);
    if put(ctx, NAMESPACE, &key, version, json!(run)).is_err() {
        return unknown(&run.id);
    }
    result(&run)
}

fn status(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    cancel: &CancelToken,
    id: &str,
) -> ToolRun {
    let (run, version) = match open_run(ctx, id) {
        Ok(Some(pair)) => pair,
        Ok(None) => return before("No Colab run with that ID was found for this conversation."),
        Err(error) => return before(error),
    };
    if run.result.is_some() {
        return result(&run);
    }
    let token = match active_token(ctx, host, config_dir, &run.grant_id, cancel) {
        Ok(token) => token,
        Err(error) => return before(error),
    };
    call(ctx, host, cancel, run, version, &token, Work::Probe)
}

pub(in crate::engine::tools) struct HomeWorkspace {
    root: Option<PathBuf>,
    read_only: Vec<PathBuf>,
}

impl HomeWorkspace {
    pub(super) fn from_turn(
        config: Option<&serde_json::Map<String, Value>>,
        fallback: &Path,
    ) -> Self {
        let remote = config
            .and_then(|config| config.get("project_remote"))
            .is_some_and(|value| {
                !matches!(value, Value::Null | Value::Bool(false)) && value.as_str() != Some("")
            });
        let root = (!remote).then(|| {
            config
                .and_then(|config| config.get("projectPath"))
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| fallback.to_owned())
        });
        let read_only = config
            .and_then(|config| config.get("readOnlyPaths"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect();
        Self { root, read_only }
    }

    fn resolve(
        &self,
        config_dir: &Path,
        files: impl IntoIterator<Item = impl AsRef<Path>>,
        write: bool,
    ) -> Result<String, &'static str> {
        let error = "Select a Home project workspace in this conversation to transfer Colab files.";
        let workspace = self
            .root
            .as_ref()
            .ok_or(error)?
            .canonicalize()
            .map_err(|_| error)?;
        let _ = config_dir.canonicalize().map_err(|_| error)?;
        let protected_raw = resolve_protected_dirs(Some(config_dir), None);
        let mut protected_dirs = Vec::with_capacity(protected_raw.len());
        for dir in &protected_raw {
            protected_dirs.push(canonicalize_for_policy(dir).map_err(|_| error)?);
        }
        // Allow a workspace that is an ancestor of in-tree server directories
        // (e.g. a checkout containing `data/`), because every transferred file
        // is individually resolved and checked against `protected_dirs` below;
        // reject any workspace at or inside a protected server directory.
        if !workspace.is_dir()
            || workspace.parent().is_none()
            || protected_dirs.iter().any(|dir| workspace.starts_with(dir))
        {
            return Err(error);
        }
        let read_only: Vec<PathBuf> = if write {
            let mut roots = Vec::with_capacity(self.read_only.len());
            for path in &self.read_only {
                let canonical = canonicalize_for_policy(path).map_err(|_| {
                    "The selected Home destination is read-only in this conversation."
                })?;
                roots.push(canonical);
            }
            roots
        } else {
            Vec::new()
        };
        for file in files {
            let file_ref = file.as_ref();
            if file_ref.is_absolute() {
                return Err("Colab file transfers must stay inside the selected Home workspace.");
            }
            let Some(file_str) = file_ref.to_str() else {
                return Err("Colab file transfers must stay inside the selected Home workspace.");
            };
            let path = resolve_confined_path(&workspace, file_str).map_err(|_| {
                "Colab file transfers must stay inside the selected Home workspace."
            })?;
            if protected_dirs.iter().any(|dir| paths_overlap(&path, dir)) {
                return Err("Colab file transfers cannot access Tofu server storage.");
            }
            if read_only.iter().any(|root| path.starts_with(root)) {
                return Err("The selected Home destination is read-only in this conversation.");
            }
        }
        workspace.into_os_string().into_string().map_err(|_| error)
    }
}

fn download(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    workspace: &HomeWorkspace,
    id: &str,
    value: Value,
    cancel: &CancelToken,
) -> ToolRun {
    let Ok(mut file) = serde_json::from_value::<DownloadFile>(value) else {
        return before("Supply download.path inside the Colab run and download.to inside Home.");
    };
    file.path = match remote_file_path(&file.path) {
        Ok(path) => path,
        Err(error) => return before(&error),
    };
    file.to = match file_path(&file.to) {
        Ok(path) => path,
        Err(error) => return before(&error),
    };
    let workspace = match workspace.resolve(config_dir, [&file.to], true) {
        Ok(workspace) => workspace,
        Err(error) => return before(error),
    };
    let run = match open_run(ctx, id) {
        Ok(Some((run, _))) => run,
        Ok(None) => return before("No Colab run with that ID was found for this conversation."),
        Err(error) => return before(error),
    };
    let bearer = match active_token(ctx, host, config_dir, &run.grant_id, cancel) {
        Ok(bearer) => bearer,
        Err(error) => return before(error),
    };
    let request = json!({
        "owner_user_id":ctx.owner_user_id, "bearer":bearer, "runtime":run.runtime,
        "run_id":run.id, "shared_files":run.shared_files, "workspace":workspace, "download":file,
    });
    match host.request("native_colab_download", request, Some(cancel)) {
        Ok(reply) if reply["run_id"] == id
            && serde_json::from_value::<FileReceipt>(reply["file"].clone())
                .is_ok_and(|receipt| receipt.path == file.to) =>
        {
            ToolRun::Finished { output: reply.to_string(), is_error:false }
        }
        Err(error) if matches!(error.kind.as_str(), "invalid" | "error") => ToolRun::Finished {
            output: error.message,
            is_error: true,
        },
        _ => ToolRun::LostAfterEntry {
            detail: format!("The Home copy for Colab run {id} is unconfirmed. Repeat the download with the same paths to verify it."),
        },
    }
}

pub(in crate::engine::tools) fn execute(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    workspace: &HomeWorkspace,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if let Err(result) = ctx.verify_owner() {
        return result;
    }
    if args.get("run_id").is_some() {
        let Some(id) = args["run_id"].as_str().filter(|id| valid_run_id(id)) else {
            return before("Supply a valid Colab run_id.");
        };
        if ["code", "allocation_id", "inputs"]
            .iter()
            .any(|key| args.get(key).is_some())
        {
            return before(
                "Supply run_id to check a receipt. Add only download to fetch an output.",
            );
        }
        return match args.get("download") {
            Some(file) => download(ctx, host, config_dir, workspace, id, file.clone(), cancel),
            None => status(ctx, host, config_dir, cancel, id),
        };
    }
    if args.get("download").is_some() {
        return before("Downloading a Colab output requires its run_id.");
    }
    let Some(code) = args["code"].as_str().filter(|code| !code.trim().is_empty()) else {
        return before("Python source is required to start a Colab run.");
    };
    let inputs = match args.get("inputs") {
        Some(inputs) => match normalize_inputs(inputs.clone()) {
            Ok(inputs) => inputs,
            Err(error) => return before(&error),
        },
        None => Vec::new(),
    };
    let workspace = if inputs.is_empty() {
        None
    } else {
        match workspace.resolve(config_dir, inputs.iter().map(|input| &input.path), false) {
            Ok(workspace) => Some(workspace),
            Err(error) => return before(error),
        }
    };
    let explicit_allocation = args
        .get("allocation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (allocation_id, grant_id, runtime, token) = if let Some(id) = explicit_allocation {
        if !valid_change_id(id) {
            return before("A ready Colab allocation ID is required.");
        }
        let (grant_id, runtime) = match allocation(ctx, id) {
            Ok(assignment) => assignment,
            Err(error) => return before(error),
        };
        let token = match active_token(ctx, host, config_dir, &grant_id, cancel) {
            Ok(token) => token,
            Err(error) => return before(error),
        };
        (id.to_owned(), grant_id, runtime, token)
    } else {
        let requirements: RuntimeRequirement = match args.get("requirements") {
            Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
                Ok(req) => req,
                Err(_) => return before("Invalid Colab hardware requirements."),
            },
            _ => RuntimeRequirement::default(),
        };
        if let Err(detail) = requirements.validate() {
            return before(detail);
        }
        match auto_resolve_allocation(ctx, host, config_dir, &requirements, cancel) {
            Ok(resolved) => resolved,
            Err(error) => return before(error),
        }
    };
    let code_sha256 = format!("{:x}", Sha256::digest(code.as_bytes()));
    // A model retry can carry a fresh tool-call ID. Within one task the
    // same allocation and source still refer to the same execution.
    let mut identity = json!([
        ctx.owner_user_id,
        ctx.conversation_id,
        ctx.task_id,
        allocation_id,
        code_sha256
    ]);
    if !inputs.is_empty() {
        identity
            .as_array_mut()
            .expect("run identity array")
            .push(json!(inputs));
    }
    let digest = format!("{:x}", Sha256::digest(identity.to_string()));
    let id = format!("crun-{}", &digest[..32]);
    match open_run(ctx, &id) {
        Ok(Some((run, _)))
            if run.allocation_id == allocation_id && run.code_sha256 == code_sha256 =>
        {
            return status(ctx, host, config_dir, cancel, &id);
        }
        Ok(Some(_)) => return before("The Colab run ID has already been reserved for other work."),
        Ok(None) => {}
        Err(error) => return before(error),
    }
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let run = Run {
        id,
        owner: ctx.owner_user_id,
        conversation_id: ctx.conversation_id.into(),
        task_id: ctx.task_id.into(),
        allocation_id,
        grant_id,
        runtime,
        code_sha256,
        shared_files: true,
        result: None,
    };
    // Do not use a replayable command ID for this claim. A duplicate CAS
    // receipt must never serve as a second permission to dispatch Python.
    let key = change_key(ctx.owner_user_id, &run.id);
    let version = match put(ctx, NAMESPACE, &key, 0, json!(run)) {
        Ok(version) => version,
        Err(_) => return unknown(&run.id),
    };
    call(
        ctx,
        host,
        cancel,
        run,
        version,
        &token,
        Work::Start {
            source: code,
            files: workspace.as_deref().map(|path| (path, inputs.as_slice())),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_form_refresh_body_returns_typed_error_instead_of_panicking() {
        assert_eq!(
            refresh_form(Body::Empty),
            Err("The Colab refresh request is malformed.")
        );
        assert_eq!(
            refresh_form(Body::Json(json!({"grant_type":"refresh_token"}))),
            Err("The Colab refresh request is malformed.")
        );
        assert_eq!(
            refresh_form(Body::Form("grant_type=refresh_token".into())),
            Ok("grant_type=refresh_token".into())
        );
    }
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tofu-colab-confine-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn colab_workspace_rejects_data_descendants_and_symlink_escapes() {
        let _lock = super::super::storage::tests::MOUNT_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let tmp = TempDir::new("ws");
        let srv = tmp.0.join("srv");
        let data_dir = srv.join("data");
        let data_sub = data_dir.join("nested");
        let config_dir = data_dir.join("config");
        let logs_dir = srv.join("logs");
        let uploads_dir = srv.join("uploads");
        let project = srv.join("project");
        let read_only = project.join("readonly");
        for dir in [&data_sub, &config_dir, &logs_dir, &uploads_dir, &read_only] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(config_dir.join("auth.json"), "{}").unwrap();
        fs::write(read_only.join("locked.bin"), "ro").unwrap();
        fs::write(project.join("input.csv"), "a,b").unwrap();

        let _g_data = super::super::storage::tests::EnvGuard::remove("TOFU_DATA_DIR");
        let _g_cfg = super::super::storage::tests::EnvGuard::remove("TOFU_CONFIG_DIR");
        let _g_logs = super::super::storage::tests::EnvGuard::remove("TOFU_LOGS_DIR");
        let _g_uploads = super::super::storage::tests::EnvGuard::remove("TOFU_UPLOADS_DIR");

        // Workspace inside data/, config/, logs/, or uploads/ must be rejected.
        for bad_ws in [&data_dir, &data_sub, &config_dir, &logs_dir, &uploads_dir] {
            let hw = HomeWorkspace {
                root: Some(bad_ws.clone()),
                read_only: Vec::new(),
            };
            assert!(
                hw.resolve(&config_dir, ["file.txt"], false).is_err(),
                "expected protected workspace {} to be rejected",
                bad_ws.display()
            );
        }

        // Valid sibling workspace accepts a normal file and a nested new download destination.
        let ok_hw = HomeWorkspace {
            root: Some(project.clone()),
            read_only: vec![read_only.clone()],
        };
        assert!(ok_hw.resolve(&config_dir, ["input.csv"], false).is_ok());
        assert!(ok_hw
            .resolve(&config_dir, ["results/out.bin"], true)
            .is_ok());
        assert!(ok_hw
            .resolve(&config_dir, ["readonly/locked.bin"], true)
            .is_err());

        // Relocated TOFU_DATA_DIR is also protected.
        let alt_data = tmp.0.join("alt").join("data");
        fs::create_dir_all(alt_data.join("sub")).unwrap();
        {
            let _g_alt = super::super::storage::tests::EnvGuard::set("TOFU_DATA_DIR", &alt_data);
            let alt_hw = HomeWorkspace {
                root: Some(alt_data.join("sub")),
                read_only: Vec::new(),
            };
            assert!(
                alt_hw.resolve(&config_dir, ["x.txt"], false).is_err(),
                "expected TOFU_DATA_DIR descendant workspace to be rejected"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Symlink inside project pointing to config/ outside project.
            symlink(config_dir.join("auth.json"), project.join("cfg_link")).unwrap();
            assert!(
                ok_hw.resolve(&config_dir, ["cfg_link"], false).is_err(),
                "expected symlink to config to be rejected"
            );

            // Symlink inside project pointing into read_only directory (existing and dangling).
            symlink(read_only.join("locked.bin"), project.join("ro_link")).unwrap();
            symlink(read_only.join("future.bin"), project.join("ro_dangling")).unwrap();
            assert!(
                ok_hw.resolve(&config_dir, ["ro_link"], true).is_err(),
                "expected symlink into read_only to be rejected on write"
            );
            assert!(
                ok_hw.resolve(&config_dir, ["ro_dangling"], true).is_err(),
                "expected dangling symlink into read_only to be rejected on write"
            );

            // Ancestor workspace (e.g. checkout containing in-tree data/) allows regular files
            // outside protected dirs, but rejects symlinks reaching config/data/logs/uploads.
            let ancestor_hw = HomeWorkspace {
                root: Some(srv.clone()),
                read_only: Vec::new(),
            };
            assert!(ancestor_hw
                .resolve(&config_dir, ["project/input.csv"], false)
                .is_ok());
            symlink(config_dir.join("auth.json"), srv.join("sneaky_cfg")).unwrap();
            symlink(uploads_dir.join("u.bin"), srv.join("sneaky_upload")).unwrap();
            symlink(logs_dir.join("s.log"), srv.join("sneaky_log")).unwrap();
            for bad in [
                "sneaky_cfg",
                "sneaky_upload",
                "sneaky_log",
                "logs/s.log",
                "uploads/u.bin",
            ] {
                assert!(
                    ancestor_hw.resolve(&config_dir, [bad], false).is_err(),
                    "expected ancestor workspace path {bad} to be rejected"
                );
            }
        }
    }
}
