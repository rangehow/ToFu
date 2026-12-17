//! Task-local, descriptor-pinned file witnesses for native working-facts tools.
//! A read stages metadata. A committed, unchanged tool completion makes it usable.

use super::fs_ops::tool_read_file_with_prefix;
use crate::engine::{
    cancel::CancelToken,
    types::{ToolCall, ToolRun},
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Instant,
};
use tofu_memory::working_facts::{canonical_digest, sources::acquisition_duration};
use tofu_resource_fabric::{
    migration::{FileAccess, FileQuoteMatch, ScopedFilesystem},
    path::normalize_relative,
    workspace_file::FileRead,
};

pub(super) struct TaskSources {
    pub(super) tenant: Option<String>,
    pub(super) files: FileSources,
    pub(super) tools: super::working_fact_tool_sources::ToolSources,
    claim: crate::engine::storage_v2::WorkerClaim,
    pub(super) confirmed_consumption: Mutex<Option<Map<String, Value>>>,
    turn: String,
    attempt: String,
}

impl TaskSources {
    /// The Turn this scope was bound to; the actor recorded for a tool effect.
    pub(super) fn turn_id(&self) -> &str {
        &self.turn
    }

    pub(super) fn new(
        tenant: Option<String>,
        turn: String,
        attempt: String,
        claim: crate::engine::storage_v2::WorkerClaim,
    ) -> Self {
        let capacity = receipt_capacity();
        Self {
            tenant,
            files: FileSources::new(capacity),
            tools: super::working_fact_tool_sources::ToolSources::new(capacity),
            claim,
            confirmed_consumption: Mutex::new(None),
            turn,
            attempt,
        }
    }

    pub(super) fn consumer_execution<'a>(
        &'a self,
        task: &'a str,
    ) -> tofu_contracts::working_facts_records::ConsumerExecution<'a> {
        tofu_contracts::working_facts_records::ConsumerExecution {
            task,
            turn: &self.turn,
            attempt: &self.attempt,
        }
    }

    pub(super) fn admission(&self) -> Value {
        json!({
            "turn_id": self.turn,
            "attempt_id": self.attempt,
            "worker_claim": self.claim.to_json(),
        })
    }

    pub(super) fn is_live(
        &self,
        client: &tofu_storage_client::StorageV2Client,
        task: &str,
        cancel: &CancelToken,
    ) -> bool {
        use crate::engine::storage_v2::{verify_worker_claim_state, worker_cancellation_requested};
        !cancel.is_cancelled()
            && verify_worker_claim_state(
                client,
                task,
                &self.claim,
                crate::engine::serve::now_unix_ms(),
            )
            .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
    }
}

#[derive(Clone)]
pub(super) struct FileWitness {
    pub(super) descriptor: Value,
    root: PathBuf,
    identity: [u64; 2],
    relative: String,
    task: String,
    call: String,
}

impl FileWitness {
    pub(super) fn verify(
        &self,
        source: &Value,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> io::Result<FileQuoteMatch> {
        let Some(quote) = source["quote"].as_str() else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read(path) if path == self.relative => check(cancel, deadline),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        ScopedFilesystem::open(&self.root, &authorize)?.verify_text_quote(
            &self.relative,
            self.identity,
            self.descriptor["version"].as_str().expect("issued digest"),
            quote,
            || check(cancel, deadline),
        )
    }

    pub(super) fn seal(&self) -> Value {
        json!({
            "root": self.root,
            "path": self.descriptor["path"],
            "rootIdentity": self.identity,
            "taskId": self.task,
            "callId": self.call,
        })
    }

    fn matches(&self, source: &Value) -> bool {
        ["kind", "id", "version", "path"]
            .iter()
            .all(|field| self.descriptor[*field] == source[*field])
    }
}

struct Pending {
    round: u32,
    call: String,
    output_digest: [u8; 32],
    witnesses: VecDeque<FileWitness>,
}

#[derive(Default)]
struct Bank {
    pending: VecDeque<Pending>,
    issued: VecDeque<FileWitness>,
}

pub(super) struct FileSources {
    bank: Mutex<Bank>,
    capacity: usize,
}

impl FileSources {
    fn new(capacity: usize) -> Self {
        Self {
            bank: Mutex::new(Bank::default()),
            capacity,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn capture(
        &self,
        workspace: &Path,
        owner: u64,
        tenant: Option<&str>,
        conversation: &str,
        task: &str,
        round: u32,
        call: &ToolCall,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        if self.capacity == 0
            || !workspace.is_absolute()
            || conversation.is_empty()
            || task.is_empty()
        {
            return failed("The current task has no local working-file source scope");
        }
        let deadline = Instant::now() + acquisition_duration();
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read(_) => check(cancel, deadline),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let filesystem = match ScopedFilesystem::open(workspace, &authorize) {
            Ok(filesystem) => filesystem,
            Err(error) => return failed(error.to_string()),
        };
        let staged = RefCell::new(VecDeque::new());
        let (content, is_error) = tool_read_file_with_prefix(args, |path, max_bytes| {
            let relative = relative_to(workspace, path)?;
            let request = FileRead {
                relative: relative.clone(),
                max_bytes,
            };
            let snapshot = filesystem
                .capture_text_file(&request, || check(cancel, deadline))
                .map_err(|error| error.to_string())?;
            let path = workspace.join(&relative);
            let Some(path) = path.to_str() else {
                return Err("The physical file path must be UTF-8".into());
            };
            let id = format!(
                "file_{}",
                canonical_digest(&json!([
                    owner,
                    tenant,
                    conversation,
                    workspace,
                    snapshot.root_identity,
                    relative,
                ]))
            );
            let witness = FileWitness {
                descriptor: json!({"kind":"file","id":id,"version":snapshot.sha256,"path":path}),
                root: workspace.to_path_buf(),
                identity: snapshot.root_identity,
                relative,
                task: task.to_owned(),
                call: call.id.clone(),
            };
            push_witness(&mut staged.borrow_mut(), witness, self.capacity);
            Ok(snapshot.prefix)
        });
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: false };
        }
        if is_error {
            return failed(content);
        }
        if let Err(error) = check(cancel, deadline) {
            return failed(error.to_string());
        }
        let witnesses = staged.into_inner();
        let sources: Vec<_> = witnesses
            .iter()
            .map(|witness| &witness.descriptor)
            .collect();
        let output = json!({"content":content,"sources":sources}).to_string();
        let mut bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        bank.pending
            .retain(|entry| entry.round != round || entry.call != call.id);
        bank.pending.push_back(Pending {
            round,
            call: call.id.clone(),
            output_digest: Sha256::digest(output.as_bytes()).into(),
            witnesses,
        });
        while bank
            .pending
            .iter()
            .map(|entry| entry.witnesses.len())
            .sum::<usize>()
            > self.capacity
        {
            bank.pending.pop_front();
        }
        ToolRun::Finished {
            output,
            is_error: false,
        }
    }

    pub(super) fn publish(&self, event: &Value, cancel: &CancelToken) {
        let Some(round) = event["roundNum"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
        else {
            return;
        };
        let Some(call) = event["toolCallId"].as_str() else {
            return;
        };
        let mut bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        let Some(index) = bank
            .pending
            .iter()
            .position(|entry| entry.round == round && entry.call == call)
        else {
            return;
        };
        let pending = bank
            .pending
            .remove(index)
            .expect("located staged completion");
        let committed_digest = event["toolContent"]
            .as_str()
            .map(|text| <[u8; 32]>::from(Sha256::digest(text.as_bytes())));
        if !cancel.is_cancelled()
            && event["isError"] == false
            && event["toolName"] == "read_files"
            && committed_digest == Some(pending.output_digest)
        {
            for witness in pending.witnesses {
                push_witness(&mut bank.issued, witness, self.capacity);
            }
        }
    }

    pub(super) fn resolve(&self, source: &Value) -> Option<FileWitness> {
        let bank = self.bank.lock().unwrap_or_else(|error| error.into_inner());
        bank.issued
            .iter()
            .rev()
            .find(|witness| witness.matches(source))
            .cloned()
    }
}

fn push_witness(bank: &mut VecDeque<FileWitness>, witness: FileWitness, capacity: usize) {
    bank.retain(|old| !old.matches(&witness.descriptor));
    bank.push_back(witness);
    while bank.len() > capacity {
        bank.pop_front();
    }
}

fn relative_to(workspace: &Path, input: &str) -> Result<String, String> {
    if input.starts_with('~') || input.contains("://") {
        return Err("A file witness requires a concrete local project path".to_owned());
    }
    let candidate = Path::new(input);
    let relative = if candidate.is_absolute() {
        candidate
            .strip_prefix(workspace)
            .map_err(|_| "The file is outside the task workspace".to_owned())?
    } else {
        candidate
    };
    let relative = relative.to_str().ok_or("The file path must be UTF-8")?;
    normalize_relative(relative).map_err(|error| error.to_string())
}

fn check(cancel: &CancelToken, deadline: Instant) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::from(io::ErrorKind::TimedOut));
    }
    Ok(())
}

pub(super) fn receipt_capacity() -> usize {
    const ENV: &str = "TOFU_TOOL_RESULT_CACHE_CAPACITY";
    static DEFAULT: OnceLock<usize> = OnceLock::new();
    std::env::var(ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            *DEFAULT.get_or_init(|| {
                let contract: Value = serde_json::from_str(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../contracts/resource_policy_v1.json"
                )))
                .expect("resource policy contract");
                contract["launch_settings"][ENV]["defaults"]["personal"]
                    .as_u64()
                    .expect("tool receipt retention default") as usize
            })
        })
}

fn failed(output: impl Into<String>) -> ToolRun {
    ToolRun::Finished {
        output: output.into(),
        is_error: true,
    }
}
