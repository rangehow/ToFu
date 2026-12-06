//! Verified local one-file replacement with the existing project write evidence.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tofu_project::file_write_journal::{Replacement, MAX_IMAGE_BYTES};
use tofu_resource_fabric::migration::{FileAccess, FileCreationConflict, ScopedFilesystem};

use super::super::ports::{ToolEventPublisher, FILE_WRITE_PREPARED};
use super::super::storage_v2::{
    verify_worker_claim_state, worker_cancellation_requested, WorkerClaim,
};
use super::super::types::ToolRun;
use super::{CancelToken, ProductionToolPort, ToolCall};

pub(in crate::engine) struct Binding {
    pub data_root: PathBuf,
    pub turn_id: String,
    pub claim: WorkerClaim,
}

impl Binding {
    pub(super) fn run(
        &self,
        tools: &ProductionToolPort,
        call: &ToolCall,
        operation_id: &str,
        publish: &ToolEventPublisher,
        cancel: &CancelToken,
    ) -> Option<ToolRun> {
        if call.name != "write_file" || tools.dag_read_only {
            return None;
        }
        let args: Value = serde_json::from_str(&call.arguments).ok()?;
        let path = args["path"].as_str().or_else(|| args["Path"].as_str())?;
        let content = args["content"]
            .as_str()
            .or_else(|| args["Content"].as_str())
            .unwrap_or("");
        let append = args["append"]
            .as_bool()
            .or_else(|| args["Append"].as_bool())
            .unwrap_or(false);
        let overwrite = args["overwrite"]
            .as_bool()
            .or_else(|| args["Overwrite"].as_bool())
            .unwrap_or(true);
        if append
            || content.len() > MAX_IMAGE_BYTES
            || Path::new(path).is_absolute()
            || tofu_project::undo_intents_core::wi_validate_relative_path(&Value::from(path))
                .is_err()
            || path.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX)
        {
            return None;
        }
        let client = tools.storage_client.as_ref()?;
        let live = || {
            !cancel.is_cancelled()
                && verify_worker_claim_state(
                    client,
                    &tools.task_id,
                    &self.claim,
                    crate::engine::serve::now_unix_ms(),
                )
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        };
        let authorize = |access: FileAccess<'_>| {
            if matches!(access, FileAccess::Read(selected) | FileAccess::Write(selected) if selected == path)
                && !cancel.is_cancelled()
            {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        };
        let opened = (|| -> io::Result<_> {
            let fs = ScopedFilesystem::open(&tools.workspace, &authorize)?;
            let identity = fs.root_identity()?;
            let previous = fs.read_write_preimage_bounded(path, MAX_IMAGE_BYTES)?;
            Ok((fs, identity, previous))
        })();
        let (fs, root_identity, previous) = match opened {
            Ok(value) => value,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::FileTooLarge
                ) =>
            {
                return None
            }
            Err(error) => return Some(refused(error)),
        };
        if previous.is_some() && !overwrite {
            return None;
        }
        if previous.as_deref() == Some(content.as_bytes()) {
            return Some(ToolRun::Finished {
                output: "The file already contains the requested content.".into(),
                is_error: false,
            });
        }
        let Some(root) = tools.workspace.to_str() else {
            return Some(refused(io::Error::other(
                "The managed workspace has no UTF-8 path",
            )));
        };
        let replacement = Replacement {
            change_id: operation_id,
            root,
            root_identity,
            path,
            conversation: &tools.conversation_id,
            task: &tools.task_id,
            previous: previous.as_deref(),
            content: content.as_bytes(),
        };
        let reference = replacement.reference();
        if !live() || !acknowledged(publish, FILE_WRITE_PREPARED, reference.clone()) || !live() {
            return Some(refused(io::Error::other(
                "The project write intent was not acknowledged",
            )));
        }

        let _path = tools.file_mutex.lock_paths(&[tools.workspace.join(path)]);
        let journal = match replacement.lock(&self.data_root) {
            Ok(journal) => journal,
            Err(error) => return Some(refused(error)),
        };
        if !live() {
            return Some(ToolRun::Cancelled { entered: false });
        }
        let stage_name = format!(".tofu_atomic_{operation_id}");
        let mut durably_prepared = false;
        let mut prepare = |staged_identity| {
            journal.prepare(&stage_name, staged_identity)?;
            durably_prepared = true;
            if !live() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        };
        let result = if let Some(previous) = previous.as_deref() {
            fs.replace_journaled_file(
                path,
                previous,
                content.as_bytes(),
                root_identity,
                &stage_name,
                &mut prepare,
            )
        } else {
            fs.create_journaled_file(
                path,
                content.as_bytes(),
                root_identity,
                &stage_name,
                &mut prepare,
            )
        };
        if let Err(error) = result {
            if durably_prepared
                && error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<FileCreationConflict>())
            {
                return match journal.archive_unpublished_creation() {
                    Ok(()) => Some(refused(error)),
                    Err(archive_error) => Some(ToolRun::LostAfterEntry {
                        detail: format!(
                            "{error}. Could not archive the write intent: {archive_error}"
                        ),
                    }),
                };
            }
            if durably_prepared
                || error.get_ref().is_some_and(|error| {
                    error.is::<tofu_resource_fabric::migration::FileDurabilityError>()
                })
            {
                return Some(ToolRun::LostAfterEntry {
                    detail: error.to_string(),
                });
            }
            return Some(refused(error));
        }
        if let Err(error) = journal.commit() {
            return Some(ToolRun::LostAfterEntry {
                detail: error.to_string(),
            });
        }
        let mut output = format!("wrote {} bytes to {path}", content.len());
        if previous.is_none() {
            output =
                tofu_project::modifications_cmd_core::created_file_receipt(&reference, &output)
                    .to_string();
        }
        Some(ToolRun::Finished {
            output,
            is_error: false,
        })
    }
}

fn acknowledged(publish: &ToolEventPublisher, kind: &'static str, fields: Value) -> bool {
    publish(kind, fields).is_some_and(|ack| ack.recv().is_ok_and(|accepted| accepted))
}

fn refused(error: io::Error) -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: error.to_string(),
    }
}
