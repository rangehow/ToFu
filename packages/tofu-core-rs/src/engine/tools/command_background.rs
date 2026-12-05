//! Explicit local command detachment and publication to the owner's saved conversation.

use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;
use tofu_storage_client::{StorageBackend, StorageV2Client};
use tofu_tasks_handlers::handlers::gateway_project::build_background_completion_envelope;

use super::command::{CommandOutcome, CommandSpec};
use super::command_services::CommandServiceLease;
use super::ProductionToolPort;
use crate::engine::cancel::CancelToken;
use crate::engine::resident::BackgroundCommandHandle;
use crate::engine::types::ToolRun;

pub(super) fn missing_destination() -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: json!({
            "error":"no_saved_conversation",
            "message":"Background command completion requires a Turn in its own saved conversation.",
            "nextAction":"Run the command without background:true."
        }).to_string(),
    }
}

pub(super) struct Delivery {
    storage: Arc<StorageV2Client>,
    conversation: String,
}

impl Delivery {
    pub(super) fn admit(port: &ProductionToolPort, cancel: &CancelToken) -> Result<Self, ToolRun> {
        if cancel.is_cancelled() {
            return Err(ToolRun::Cancelled { entered: false });
        }
        if !port.command_background
            || port.conversation_id.is_empty()
            || !port.registry.as_ref().is_some_and(|registry| {
                registry.owns_active_conversation(
                    port.owner_user_id,
                    &port.task_id,
                    &port.conversation_id,
                )
            })
        {
            return Err(missing_destination());
        }
        let Some(storage) = port.storage_client.as_ref().filter(|client| {
            cfg!(unix)
                && matches!(
                    client.backend(),
                    StorageBackend::TofuDb | StorageBackend::Sqlite
                )
                && client.owner_id() == port.owner_user_id
        }) else {
            return Err(ToolRun::RefusedBeforeEntry {
                reason: "The selected storage or runtime cannot publish background command completion. Run this command in the foreground.".into(),
            });
        };
        let scope = json!({"conv_id":port.conversation_id,"user_id":port.owner_user_id,"derive_messages":false});
        let saved = storage
            .query_with_wait("conversation.get", scope.as_object(), None, None, false)
            .map_err(|_| ToolRun::RefusedBeforeEntry {
                reason: "The saved conversation for background command completion is unavailable."
                    .into(),
            })?;
        if !saved.is_object() {
            return Err(missing_destination());
        }
        if cancel.is_cancelled() {
            return Err(ToolRun::Cancelled { entered: false });
        }
        Ok(Self {
            storage: Arc::clone(storage),
            conversation: port.conversation_id.clone(),
        })
    }

    pub(super) fn track(
        self,
        spec: &CommandSpec,
        cancel: &CancelToken,
        child: Child,
        stdout: Option<JoinHandle<String>>,
        stderr: Option<JoinHandle<String>>,
        services: Option<CommandServiceLease>,
    ) -> CommandOutcome {
        let pid = child.id();
        let command_id = format!("bg_{}", crate::round::random_hex(6));
        let conversation = self.conversation.clone();
        let mut child = Some(child);
        let accepted = !cancel.is_cancelled()
            && spec.registry.as_ref().is_some_and(|registry| {
                registry.register_direct_background_command(
                    spec.owner_user_id,
                    &spec.task_id,
                    &conversation,
                    || {
                        BackgroundCommandHandle::spawn_tracker_with_completion(
                            spec.owner_user_id,
                            spec.task_id.clone(),
                            self.conversation.clone(),
                            command_id.clone(),
                            spec.command.clone(),
                            pid,
                            child.take().expect("untracked child"),
                            stdout,
                            stderr,
                            services,
                            Some(Completion {
                                delivery: self,
                                command_id: command_id.clone(),
                                command: spec.command.clone(),
                                deadline: spec
                                    .timeout
                                    .and_then(|timeout| Instant::now().checked_add(timeout)),
                            }),
                        )
                    },
                )
            });
        if let Some(mut child) = child {
            let _ = terminate(&mut child);
        }
        CommandOutcome {
            exit_code: None,
            signal: None,
            timed_out: false,
            cancelled: !accepted,
            backgrounded: accepted,
            background_command_id: accepted.then_some(command_id),
            error_kind: (!accepted).then(|| "cancelled".into()),
            stdout: String::new(),
            stderr: String::new(),
            pid: Some(pid),
        }
    }
}

pub(in crate::engine) struct Completion {
    delivery: Delivery,
    command_id: String,
    command: String,
    deadline: Option<Instant>,
}

impl Completion {
    pub(in crate::engine) fn wait_for_exit(&self, child: &mut Child) -> (Option<ExitStatus>, bool) {
        let Some(deadline) = self.deadline else {
            return (child.wait().ok(), false);
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return (Some(status), false),
                Ok(None) if Instant::now() >= deadline => return (terminate(child).ok(), true),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => return (terminate(child).ok(), false),
            }
        }
    }

    pub(in crate::engine) fn publish(
        self,
        status: Option<ExitStatus>,
        timed_out: bool,
        stdout: String,
        stderr: String,
    ) {
        let Some(status) = status else {
            eprintln!(
                "background command {} could not establish a subprocess exit",
                self.command_id
            );
            return;
        };
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;
        let exit_code = status.code();
        let mut status_fields = json!({"timedOut":timed_out});
        if let Some(code) = exit_code {
            status_fields["exitCode"] = json!(code);
        }
        let result = CommandOutcome {
            exit_code,
            signal,
            timed_out,
            cancelled: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout,
            stderr,
            pid: None,
        }
        .format_tool_output(&self.command);
        let envelope = build_background_completion_envelope(
            &self.command_id,
            &self.command,
            &result,
            &status_fields,
        );
        let timestamp = crate::engine::resident::now_unix_ms();
        let payload = json!({
            "conv_id": self.delivery.conversation,
            "user_id": self.delivery.storage.owner_id(),
            "queue_id": format!("background:{}", self.command_id),
            "kind": "background_receipt",
            "priority": 80,
            "message": {
                "text": envelope["payload"],
                "_backgroundCommand": self.command_id,
                "_backgroundCommandCompletion": envelope["record"],
                "timestamp": timestamp,
            },
            "config": {},
            "created_at_ms": timestamp,
        });
        let id = payload["queue_id"].as_str();
        if let Err(error) =
            self.delivery
                .storage
                .command("queue.enqueue", payload.as_object(), id, None)
        {
            eprintln!(
                "background command {} completion publication failed ({})",
                self.command_id, error.code
            );
        }
    }
}

fn terminate(child: &mut Child) -> std::io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        super::command::reap_process_group(child, child.id() as libc::pid_t)
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        child.wait()
    }
}
