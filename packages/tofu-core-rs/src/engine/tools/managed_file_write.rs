//! Verified local one-file replacement with the existing project write evidence.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tofu_contracts::project_file_write::supports_managed_replacement;
use tofu_project::file_write_journal::{Replacement, MAX_IMAGE_BYTES};
use tofu_resource_fabric::migration::{FileAccess, FileCreationConflict, ScopedFilesystem};

use super::super::ports::{ToolEventPublisher, FILE_WRITE_PREPARED};
use super::super::storage_v2::{
    verify_worker_claim_state, worker_cancellation_requested, WorkerClaim,
};
use super::super::types::ToolRun;
use super::fs_ops::{
    apply_parsed_edit, looks_binary, parse_edits, post_edit_json_note, resolve_confined_path,
};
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
        if !supports_managed_replacement(&call.name) || tools.dag_read_only {
            return None;
        }
        let args: Value = serde_json::from_str(&call.arguments).ok()?;
        let edit = if call.name == "edit_file" {
            let [edit] = parse_edits(&args).ok()?.try_into().ok()?;
            Some(edit)
        } else {
            None
        };
        let path = match &edit {
            Some(edit) => edit.rel_path.as_str(),
            None => args["path"].as_str().or_else(|| args["Path"].as_str())?,
        };
        let supplied_content = args["content"]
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
        if (edit.is_none() && (append || supplied_content.len() > MAX_IMAGE_BYTES))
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
        // Acquire the per-path mutex BEFORE reading the preimage and computing
        // the diff so concurrent edits to the same file never race on preimage V0.
        let lock_target = resolve_confined_path(&tools.workspace, path)
            .unwrap_or_else(|_| tools.workspace.join(path));
        let _path = tools
            .file_mutex
            .lock_paths(std::slice::from_ref(&lock_target));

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
        let (content, output) = if let Some(edit) = &edit {
            let bytes = previous.as_deref()?;
            match prepare_managed_edit_output(path, bytes, edit)? {
                PreparedManagedEdit::Noop(output) => {
                    return Some(ToolRun::Finished {
                        output,
                        is_error: false,
                    });
                }
                PreparedManagedEdit::Updated { next_bytes, output } => {
                    (Cow::Owned(next_bytes), output)
                }
            }
        } else {
            if previous.is_some() && !overwrite {
                return None;
            }
            if previous.as_deref() == Some(supplied_content.as_bytes()) {
                return Some(ToolRun::Finished {
                    output: "The file already contains the requested content.".into(),
                    is_error: false,
                });
            }
            let output = prepare_managed_write_output(path, previous.as_deref(), supplied_content);
            (Cow::Borrowed(supplied_content.as_bytes()), output)
        };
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
            content: &content,
        };
        let reference = replacement.reference();
        if !live() || !acknowledged(publish, FILE_WRITE_PREPARED, reference.clone()) || !live() {
            return Some(refused(io::Error::other(
                "The project write intent was not acknowledged",
            )));
        }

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
                &content,
                root_identity,
                &stage_name,
                &mut prepare,
            )
        } else {
            fs.create_journaled_file(path, &content, root_identity, &stage_name, &mut prepare)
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
        let mut output = output;
        tools.after_file_mutation(&mut output, &[(path.to_owned(), lock_target)]);
        let output = if previous.is_none() {
            tofu_project::modifications_cmd_core::created_file_receipt(&reference, &output)
                .to_string()
        } else {
            output
        };
        Some(ToolRun::Finished {
            output,
            is_error: false,
        })
    }
}

enum PreparedManagedEdit {
    Noop(String),
    Updated { next_bytes: Vec<u8>, output: String },
}

fn prepare_managed_edit_output(
    path: &str,
    previous_bytes: &[u8],
    edit: &super::fs_ops::ParsedEdit,
) -> Option<PreparedManagedEdit> {
    if looks_binary(previous_bytes) {
        return None;
    }
    let source = std::str::from_utf8(previous_bytes).ok()?;
    let Ok(applied) = apply_parsed_edit(source, edit) else {
        return None;
    };
    let next = applied.new_content;
    if next.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mut output = format!("applied {} replacement(s) to {path}", applied.replacements);
    let hunk_receipt = tofu_project::edit_text::format_post_edit_hunk_receipt(path, source, &next);
    if !hunk_receipt.is_empty() {
        output.push('\n');
        output.push_str(&hunk_receipt);
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".json") || lower.ends_with(".jsonc") {
        let note = tofu_project::post_edit_checks::json_check(path, Some(source), &next);
        let trimmed = note.trim();
        if !trimmed.is_empty() {
            output.push('\n');
            output.push_str(trimmed);
        }
    }
    if next == source {
        return Some(PreparedManagedEdit::Noop(output));
    }
    Some(PreparedManagedEdit::Updated {
        next_bytes: next.into_bytes(),
        output,
    })
}

fn prepare_managed_write_output(
    path: &str,
    previous_bytes: Option<&[u8]>,
    supplied_content: &str,
) -> String {
    let mut output = format!("wrote {} bytes to {path}", supplied_content.len());
    let prev_str = previous_bytes.and_then(|b| std::str::from_utf8(b).ok());
    let snippet = match prev_str {
        Some(before) => {
            tofu_project::edit_text::format_post_edit_hunk_receipt(path, before, supplied_content)
        }
        None => tofu_project::edit_text::format_created_file_snippet(path, supplied_content),
    };
    if !snippet.is_empty() {
        output.push('\n');
        output.push_str(&snippet);
    }
    if let Some(note) = post_edit_json_note(path, prev_str, supplied_content) {
        output.push('\n');
        output.push_str(&note);
    }
    output
}

fn acknowledged(publish: &ToolEventPublisher, kind: &'static str, fields: Value) -> bool {
    publish(kind, fields).is_some_and(|ack| ack.recv().is_ok_and(|accepted| accepted))
}

fn refused(error: io::Error) -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_file_write_emits_shifted_line_hunk_receipts_for_edits_symbols_and_writes() {
        let source = "fn alpha() -> i32 {\n    1\n}\n\nfn beta() -> i32 {\n    1\n}\n";
        let args = json!({
            "path": "src/lib.rs",
            "symbol": "beta",
            "replacement": "fn beta() -> i32 {\n    let a = 10;\n    let b = 20;\n    a + b\n}"
        });
        let [edit] = parse_edits(&args).unwrap().try_into().ok().unwrap();
        let PreparedManagedEdit::Updated { next_bytes, output } =
            prepare_managed_edit_output("src/lib.rs", source.as_bytes(), &edit)
                .expect("symbol edit succeeds through managed_file_write")
        else {
            panic!("expected Updated");
        };
        let next = String::from_utf8(next_bytes).unwrap();
        assert!(next.contains("a + b"));
        assert!(
            output.contains("applied 1 replacement(s) to src/lib.rs")
                && output.contains("@@ src/lib.rs:L6-8 (was L6, delta +2; 9 lines) @@")
                && output.contains("+   6\t    let a = 10;"),
            "managed_file_write edit receipt must contain shifted lines + 3-line context: {output}"
        );

        let overwrite_receipt = prepare_managed_write_output(
            "src/lib.rs",
            Some(source.as_bytes()),
            "fn alpha() -> i32 {\n    99\n}\n\nfn beta() -> i32 {\n    1\n}\n",
        );
        assert!(
            overwrite_receipt.contains("wrote")
                && overwrite_receipt.contains("@@ src/lib.rs:L2 (was L2; 7 lines) @@")
                && overwrite_receipt.contains("+   2\t    99"),
            "managed_file_write overwrite receipt must include shifted diff snippet: {overwrite_receipt}"
        );

        let create_receipt = prepare_managed_write_output(
            "src/new.rs",
            None,
            "pub const X: usize = 1;\npub const Y: usize = 2;\n",
        );
        assert!(
            create_receipt.contains("@@ src/new.rs:L1-2 (created; 2 lines) @@")
                && create_receipt.contains("+   1\tpub const X: usize = 1;"),
            "managed_file_write create receipt must include created snippet: {create_receipt}"
        );
    }
}
