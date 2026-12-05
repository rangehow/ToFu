//! Owned working-fact input for a native provider request and its durable receipt.
use super::{storage_tools::StorageToolContext, working_fact_files::TaskSources, working_facts};
use crate::engine::{
    cancel::CancelToken,
    context::{estimate_message_tokens, estimate_text_tokens},
    ports::WorkingFactInput,
    types::{Message, Role},
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{sync::OnceLock, time::Instant};
use tofu_contracts::working_facts_records::{ScopedRecord, WORKER_ADMISSION};
use tofu_memory::working_facts::{
    confirm_consumer_state, max_facts, prepare_consumer_state, sources::acquisition_duration,
    validate_consumer_references,
};
use tofu_tasks_runtime::context_composer::{providers_assembly::plan_working_facts_text, registry};

pub(super) fn select(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    tokens_available: u64,
    cancel: &CancelToken,
) -> Option<WorkingFactInput> {
    if tokens_available == 0 || cancel.is_cancelled() {
        return None;
    }
    let view = working_facts::owned_view(ctx, task, cancel)?;
    let (message, references) = fit(&view, tokens_available)?;
    let already_confirmed = task
        .confirmed_consumption
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        == Some(&references);
    Some(WorkingFactInput {
        message,
        references,
        requires_confirmation: !already_confirmed,
    })
}

pub(super) fn prepare(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    input: &WorkingFactInput,
    cancel: &CancelToken,
) -> bool {
    if !input.requires_confirmation {
        return !cancel.is_cancelled();
    }
    *task
        .confirmed_consumption
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    transition(ctx, task, &input.references, Stage::Prepare, cancel)
}

pub(super) fn confirm(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    input: &WorkingFactInput,
    cancel: &CancelToken,
) {
    if input.requires_confirmation
        && transition(ctx, task, &input.references, Stage::Confirm, cancel)
    {
        *task
            .confirmed_consumption
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(input.references.clone());
    }
}

fn max_context_tokens() -> u64 {
    static TOKENS: OnceLock<u64> = OnceLock::new();
    *TOKENS.get_or_init(|| {
        registry::all_specs(None)
            .into_iter()
            .find(|spec| spec.id == "working_facts")
            .and_then(|spec| spec.max_tokens)
            .and_then(|tokens| u64::try_from(tokens).ok())
            .expect("working facts input token budget")
    })
}

fn fit(view: &Value, tokens_available: u64) -> Option<(Message, Map<String, Value>)> {
    let budget = max_context_tokens().min(tokens_available);
    let mut request = json!({"view":view});
    let plan = plan_working_facts_text(&request);
    let candidates = plan["candidate_jsons"].as_array()?;
    let empty = Message::text(Role::System, context_section(plan["base_json"].as_str()?));
    let mut used = estimate_message_tokens(&empty);
    let mut count = 0;
    for candidate in candidates {
        used = used.saturating_add(estimate_text_tokens(candidate.as_str()?));
        if used > budget {
            break;
        }
        count += 1;
    }
    for selected in (1..=count).rev() {
        request["selected_count"] = selected.into();
        let block = plan_working_facts_text(&request);
        let message = Message::text(Role::System, context_section(block["content"].as_str()?));
        if estimate_message_tokens(&message) <= budget {
            let references =
                validate_consumer_references(&block["dependencies"], max_facts()).ok()?;
            return Some((message, references));
        }
    }
    None
}

fn context_section(body: &str) -> String {
    tofu_tasks_runtime::context_composer::sections::canonical_section("working_facts", body)
}

enum Stage {
    Prepare,
    Confirm,
}

fn transition(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    references: &Map<String, Value>,
    stage: Stage,
    cancel: &CancelToken,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let deadline = Instant::now() + acquisition_duration();
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let scope = match ScopedRecord::for_consumer(
        ctx.owner_user_id,
        task.tenant.as_deref(),
        ctx.conversation_id,
        task.consumer_execution(ctx.task_id),
        digest,
    ) {
        Ok(scope) => scope,
        Err(_) => return false,
    };
    let lookup = scope.request();
    let load = || {
        ctx.client
            .query_with_wait("record.get", Some(&lookup), Some(remaining()), None, false)
    };
    let Ok(row) = load() else {
        return false;
    };
    let Ok(view) = scope.view(&row) else {
        return false;
    };
    let (document, revision) = view.map_or((None, 0), |view| (Some(view.document), view.revision));
    let timestamp = crate::engine::serve::now_unix_ms() as i64;
    let execution = task.consumer_execution(ctx.task_id);
    let result = match stage {
        Stage::Prepare => prepare_consumer_state(
            document,
            revision,
            execution.task,
            execution.turn,
            execution.attempt,
            references,
            max_facts(),
            timestamp,
        )
        .ok(),
        Stage::Confirm => confirm_consumer_state(document, revision, references, timestamp).ok(),
    };
    let Some(mut result) = result else {
        return false;
    };
    if cancel.is_cancelled() || remaining().is_zero() {
        return false;
    }
    if result["changed"] == false {
        return true;
    }
    let Value::Object(updated) = result["document"].take() else {
        return false;
    };
    let Ok(mut write) = scope.prepare_write(updated, revision, digest) else {
        return false;
    };
    write
        .request
        .insert(WORKER_ADMISSION.into(), task.admission());
    match ctx.client.command(
        "record.put",
        Some(&write.request),
        Some(&write.command_id),
        Some(remaining()),
    ) {
        Ok(receipt) => write.matches_receipt(&receipt),
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            ) && !remaining().is_zero() =>
        {
            load().is_ok_and(|row| write.matches_readback(&row))
        }
        Err(_) => false,
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
