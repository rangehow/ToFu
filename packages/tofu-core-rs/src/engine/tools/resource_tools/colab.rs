//! The conversation tool for owner-approved Colab compute. An execution is
//! reserved in storage before leaving this process. Recovery only reads its
//! remote receipt, since Google can run an identical execution ID again.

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
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use tofu_resource_fabric::{
    changes::{change_key, valid_change_id, ChangeRecord, ColabAllocation, Settlement},
    colab::{
        Authorization, Body, GrantTokens, OAuthClient, Tokens, AUTHORIZATION_NAMESPACE,
        SECRET_PURPOSE,
    },
    colab_execution::{valid_run_id, Run, RunResult, Terminal, NAMESPACE},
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
    ToolRun::Finished {
        output: json!({
            "run_id":run.id, "runtime":run.runtime,
            "state":result.state, "output_available":result.output.is_some(),
            "output":result.output, "kernel_closed":result.kernel_closed,
        })
        .to_string(),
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

fn active_token(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    grant_id: &str,
    cancel: &CancelToken,
) -> Result<String, &'static str> {
    let path = config_dir.join("colab-oauth.json");
    let config = std::fs::read(path).map_err(|_| "Connect Google Colab in Resources.")?;
    let client = OAuthClient::from_json(&config)?;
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
    let grant = auth.grant.as_mut().filter(|grant| grant.id == grant_id && grant.client_id == client.client_id)
        .ok_or("This allocation belongs to an earlier Google grant. Review a new allocation in Resources.")?;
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
    if tokens.expires_at > now_seconds() {
        return Ok(tokens.access);
    }
    let Body::Form(form) = client.refresh(&tokens.refresh).body else {
        unreachable!()
    };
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
    put(ctx, AUTHORIZATION_NAMESPACE, &key, version, json!(auth))?;
    Ok(tokens.access)
}

fn allocation(ctx: &StorageToolContext<'_>, id: &str) -> Result<(String, String), &'static str> {
    let row = get(
        ctx,
        tofu_resource_fabric::changes::NAMESPACE,
        &change_key(ctx.owner_user_id, id),
    )?;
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

fn call(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    cancel: &CancelToken,
    mut run: Run,
    version: i64,
    bearer: &str,
    source: Option<&str>,
) -> ToolRun {
    let request = json!({
        "owner_user_id":ctx.owner_user_id,"bearer":bearer,"runtime":run.runtime,
        "session_id":run.session_id(),"execution_id":run.execution_id(),
        "probe":source.is_none(),
        "source":source.map_or_else(|| run.probe(), |source| run.cell(source)),
    });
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
    call(ctx, host, cancel, run, version, &token, None)
}

pub(in crate::engine::tools) fn execute(
    ctx: &StorageToolContext<'_>,
    host: &McpHostClient,
    config_dir: &Path,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if let Err(result) = ctx.verify_owner() {
        return result;
    }
    if let Some(id) = args["run_id"].as_str() {
        if !valid_run_id(id) || args.get("code").is_some() || args.get("allocation_id").is_some() {
            return before("Supply only a valid run_id when checking a Colab receipt.");
        }
        return status(ctx, host, config_dir, cancel, id);
    }
    let Some(allocation_id) = args["allocation_id"]
        .as_str()
        .filter(|id| valid_change_id(id))
    else {
        return before("A ready Colab allocation ID is required.");
    };
    let Some(code) = args["code"].as_str().filter(|code| !code.trim().is_empty()) else {
        return before("Python source is required to start a Colab run.");
    };
    let code_sha256 = format!("{:x}", Sha256::digest(code.as_bytes()));
    // A model retry can carry a fresh tool-call ID. Within one task the
    // same allocation and source still refer to the same execution.
    let identity = json!([
        ctx.owner_user_id,
        ctx.conversation_id,
        ctx.task_id,
        allocation_id,
        code_sha256
    ]);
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
    let (grant_id, runtime) = match allocation(ctx, allocation_id) {
        Ok(assignment) => assignment,
        Err(error) => return before(error),
    };
    let token = match active_token(ctx, host, config_dir, &grant_id, cancel) {
        Ok(token) => token,
        Err(error) => return before(error),
    };
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let run = Run {
        id,
        owner: ctx.owner_user_id,
        conversation_id: ctx.conversation_id.into(),
        task_id: ctx.task_id.into(),
        allocation_id: allocation_id.into(),
        grant_id,
        runtime,
        code_sha256,
        result: None,
    };
    // Do not use a replayable command ID for this claim. A duplicate CAS
    // receipt must never serve as a second permission to dispatch Python.
    let key = change_key(ctx.owner_user_id, &run.id);
    let version = match put(ctx, NAMESPACE, &key, 0, json!(run)) {
        Ok(version) => version,
        Err(_) => return unknown(&run.id),
    };
    call(ctx, host, cancel, run, version, &token, Some(code))
}
