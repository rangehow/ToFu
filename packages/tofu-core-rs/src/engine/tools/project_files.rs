//! First-party file tools for an exact project grant and its isolated checkout.

use super::fs_ops::{looks_binary, parse_edits, tool_read_file_with_prefix, FileEditMutex};
use crate::engine::{
    cancel::CancelToken,
    types::{ToolCall, ToolRun},
};
use serde_json::{json, Value};
use std::{cell::Cell, collections::BTreeMap, io, path::Path};
use tofu_project::dispatch_core::{
    scope_file_plan, scope_file_target_check, scope_relative_allowed,
};
use tofu_project::git_lanes_engine::ManagedReferences;
use tofu_resource_fabric::{
    migration::{FileAccess, FileDurabilityError, ScopedFilesystem},
    workspace_file::FileRead,
    workspace_mutation::FileMutation,
};

pub(crate) fn specification(name: &str) -> Value {
    let file = json!({"type":"object","properties":{"path":{"type":"string"},
        "start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}},
        "required":["path"],"additionalProperties":false});
    let (description, parameters) = match name {
        "read_files" => (
            "Read explicitly allowed UTF-8 files from the isolated checkout or its declared shared references.",
            json!({"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},"reads":{"type":"array","items":file}},"additionalProperties":false}),
        ),
        "write_file" => (
            "Write literal text to an allowed project-relative file.",
            json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"},
                "append":{"type":"boolean"},"description":{"type":"string"}},"required":["path","content"],"additionalProperties":false}),
        ),
        _ => (
            "Edit allowed files using exact text anchors.",
            json!({"type":"object","properties":{"path":{"type":"string"},"atomic":{"type":"boolean"},
                "description":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{
                    "path":{"type":"string"},"anchor":{"type":"string"},"content":{"type":"string"},
                    "replace_all":{"type":"boolean"},"description":{"type":"string"}},
                    "required":["anchor","content"],"additionalProperties":false}}},"required":["edits"],"additionalProperties":false}),
        ),
    };
    json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}})
}

pub(crate) fn run(
    call: &ToolCall,
    profile: &Value,
    workspace: &Path,
    references: Option<&ManagedReferences>,
    check_grant: impl Fn() -> io::Result<()>,
    cancel: &CancelToken,
) -> ToolRun {
    if !profile["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool == &call.name))
        || !matches!(
            call.name.as_str(),
            "read_files" | "write_file" | "edit_file"
        )
    {
        return refused("This tool is outside the accepted file grant");
    }
    let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
        return refused("The scoped tool arguments are invalid");
    };
    let admitted = scope_file_plan(profile, &call.name, &args, false);
    let Some(paths) = admitted["paths"].as_array() else {
        return refused(
            admitted["error"]
                .as_str()
                .unwrap_or("The file request was refused"),
        );
    };
    if call.name != "read_files"
        && references.is_some_and(|source| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .any(|path| source.overlaps_mutation(Path::new(path)))
        })
    {
        return refused("Managed shared references are read-only for file grants");
    }
    let read = profile["readPaths"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let write = profile["writePaths"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let permission_refused = Cell::new(false);
    let changed = Cell::new(false);
    let authorize = |access: FileAccess<'_>| {
        if cancel.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if check_grant().is_err() {
            permission_refused.set(true);
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let allowed = match access {
            FileAccess::Read(path) => {
                scope_file_target_check(&json!(path), paths, read, write, &call.name, false)["ok"]
                    == true
            }
            FileAccess::Write(path) => {
                scope_file_target_check(&json!(path), paths, read, write, &call.name, true)["ok"]
                    == true
            }
            FileAccess::CreateDirectory(path) => scope_relative_allowed(&json!(path), write, false),
        };
        if !allowed {
            permission_refused.set(true);
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    };
    let filesystem = match ScopedFilesystem::open(workspace, &authorize) {
        Ok(filesystem) => filesystem,
        Err(_) => return refused("The isolated project workspace is unavailable"),
    };
    let result = match call.name.as_str() {
        "read_files" => {
            if args["bind_sources"] == true {
                return refused("This file grant has no source-capture binding");
            }
            let (output, is_error) = tool_read_file_with_prefix(&args, |relative, max_bytes| {
                let request = FileRead {
                    relative: relative.into(),
                    max_bytes,
                };
                let result = match references.filter(|source| source.contains(Path::new(relative)))
                {
                    Some(source) => {
                        let authorize_reference = |access: FileAccess<'_>| {
                            source.verify_root()?;
                            authorize(access)
                        };
                        ScopedFilesystem::open(source.root(), &authorize_reference)
                            .and_then(|shared| shared.read_file(&request))
                    }
                    None => filesystem.read_file(&request),
                };
                result.map_err(|error| error.to_string())
            });
            let output = if is_error
                && args["reads"]
                    .as_array()
                    .is_some_and(|reads| reads.len() > 1)
            {
                "A file in the scoped read batch could not be read".to_owned()
            } else {
                output
            };
            ToolRun::Finished { output, is_error }
        }
        "write_file" => {
            let path = paths[0].as_str().expect("admitted scoped path");
            let _lock = FileEditMutex::global().lock_paths(&[workspace.join(path)]);
            mutation_result(
                path,
                filesystem.mutate_file(
                    path,
                    FileMutation::Write {
                        content: args["content"].as_str().unwrap_or_default().into(),
                        append: args["append"] == true,
                        overwrite: true,
                    },
                ),
            )
        }
        "edit_file" => edit_batch(&filesystem, workspace, &args, &changed),
        _ => unreachable!("file tool name was admitted above"),
    };
    if permission_refused.get() && !changed.get() {
        return refused("The current file grant refused the requested effect");
    }
    result
}

fn edit_batch(
    filesystem: &ScopedFilesystem<'_>,
    workspace: &Path,
    args: &Value,
    changed: &Cell<bool>,
) -> ToolRun {
    let edits = match parse_edits(args) {
        Ok(edits) => edits,
        Err(error) => return refused(error),
    };
    let mut grouped = BTreeMap::<_, Vec<_>>::new();
    for edit in edits {
        grouped.entry(edit.rel_path).or_default().push(edit.edit);
    }
    let targets = grouped
        .keys()
        .map(|path| workspace.join(path))
        .collect::<Vec<_>>();
    let _lock = FileEditMutex::global().lock_paths(&targets);
    let mut completed = Vec::new();
    let mut failures = Vec::new();
    let mut prepared = Vec::new();
    for (path, edits) in grouped {
        let (previous, mut next) = match filesystem.read_edit_preimage(&path).and_then(|bytes| {
            if looks_binary(&bytes) {
                return Err(io::Error::other("The edited file contains binary data"));
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(io::Error::other)?
                .to_owned();
            Ok((bytes, text))
        }) {
            Ok(result) => result,
            Err(error) => {
                failures.push(format!("{path}: {error}"));
                continue;
            }
        };
        let mut replacements = 0;
        for edit in edits {
            match edit.apply(&mut next) {
                Ok(count) => replacements += count,
                Err(error) => failures.push(format!("{path}: {error}")),
            }
        }
        if replacements > 0 {
            prepared.push((path, previous, next, replacements));
        }
    }
    if args["atomic"] != false && !failures.is_empty() {
        return ToolRun::Finished {
            output: failures.join("\n"),
            is_error: true,
        };
    }
    for (path, previous, next, replacements) in prepared {
        match filesystem.replace_edit(&path, &previous, next.as_bytes()) {
            Ok(_) => {
                changed.set(true);
                completed.push(format!("Applied {replacements} replacement(s) to {path}"));
            }
            Err(error) => match mutation_result(&path, Err(error)) {
                ToolRun::Finished { output, .. } => failures.push(output),
                ToolRun::Cancelled { .. } => {
                    return ToolRun::Cancelled {
                        entered: changed.get(),
                    }
                }
                uncertain => return uncertain,
            },
        }
    }
    let is_error = !failures.is_empty();
    completed.extend(failures);
    ToolRun::Finished {
        output: completed.join("\n"),
        is_error,
    }
}

fn mutation_result(path: &str, result: io::Result<String>) -> ToolRun {
    match result {
        Ok(receipt) => ToolRun::Finished {
            output: format!("{receipt} to {path}"),
            is_error: false,
        },
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            ToolRun::Cancelled { entered: false }
        }
        Err(error)
            if error
                .get_ref()
                .is_some_and(|error| error.is::<FileDurabilityError>()) =>
        {
            ToolRun::LostAfterEntry {
                detail: error.to_string(),
            }
        }
        Err(error) => ToolRun::Finished {
            output: format!("Error writing {path}: {error}"),
            is_error: true,
        },
    }
}

fn refused(reason: impl Into<String>) -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn managed_references_use_live_scoped_reads_and_refuse_writes() {
        use tofu_project::git_lanes_engine::{prepare_managed_folder, ManagedFolderOptions};

        let root = super::super::tests::temp_workspace("managed-reference-read")
            .canonicalize()
            .unwrap();
        let source = root.join("project");
        if let Some(gap) = super::super::tests::repository_free_scratch_gap(&root) {
            eprintln!(
                "SKIPPED (host_only) managed_references_use_live_scoped_reads_and_refuse_writes: {gap}"
            );
            return;
        }
        let checkout = root.join("checkout");
        fs::create_dir_all(source.join("reference")).unwrap();
        fs::create_dir_all(checkout.join("reference")).unwrap();
        fs::write(source.join("reference/note.txt"), b"live reference\n").unwrap();
        fs::write(checkout.join("reference/note.txt"), b"older copy\n").unwrap();
        fs::write(source.join("private.txt"), b"private marker\n").unwrap();
        std::os::unix::fs::symlink("../private.txt", source.join("reference/alias")).unwrap();
        prepare_managed_folder(
            &source,
            &ManagedFolderOptions {
                apply: true,
                shared_folders: vec!["reference".into()],
                ..Default::default()
            },
            || Ok(()),
        )
        .unwrap();
        let references = tofu_project::git_lanes_engine::managed_references(&source).unwrap();
        let profile = json!({"mode":"files","tools":["read_files","write_file","edit_file"],
            "readPaths":["reference"],"writePaths":["reference"]});
        let active = Cell::new(true);
        let call = |name: &str, arguments: Value| {
            run(
                &ToolCall {
                    id: "fixture".into(),
                    name: name.into(),
                    arguments: arguments.to_string(),
                },
                &profile,
                &checkout,
                references.as_ref(),
                || {
                    if active.get() {
                        Ok(())
                    } else {
                        Err(io::Error::from(io::ErrorKind::PermissionDenied))
                    }
                },
                &CancelToken::new(),
            )
        };
        assert_eq!(
            call("read_files", json!({"path":"reference/note.txt"})),
            ToolRun::Finished {
                output: "live reference\n".into(),
                is_error: false
            }
        );
        assert!(matches!(
            call("read_files", json!({"path":"reference/alias"})),
            ToolRun::Finished { is_error: true, .. }
        ));
        assert!(matches!(
            call("read_files", json!({"path":"private.txt"})),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        assert!(matches!(
            call(
                "write_file",
                json!({"path":"reference/note.txt","content":"overwrite"})
            ),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        assert_eq!(
            fs::read(checkout.join("reference/note.txt")).unwrap(),
            b"older copy\n"
        );
        assert_eq!(
            fs::read(source.join("reference/note.txt")).unwrap(),
            b"live reference\n"
        );
        active.set(false);
        assert!(matches!(
            call("read_files", json!({"path":"reference/note.txt"})),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        active.set(true);
        fs::rename(&source, root.join("previous-project")).unwrap();
        fs::create_dir_all(source.join("reference")).unwrap();
        fs::write(source.join("reference/note.txt"), b"replacement root").unwrap();
        assert!(matches!(
            call("read_files", json!({"path":"reference/note.txt"})),
            ToolRun::Finished { is_error: true, .. }
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_files_admit_only_explicit_calls_and_refuse_revoked_writes() {
        let root = super::super::tests::temp_workspace("scoped-project-files")
            .canonicalize()
            .unwrap();
        fs::create_dir(root.join("allowed")).unwrap();
        fs::write(root.join("allowed/file.txt"), "old\n").unwrap();
        fs::write(root.join("other.txt"), "private\n").unwrap();
        let profile = json!({"mode":"files","tools":["read_files","write_file","edit_file"],
            "readPaths":["allowed"],"writePaths":["allowed"]});
        let active = Cell::new(true);
        let run_tool = |name: &str, args: Value| {
            run(
                &ToolCall {
                    id: "fixture".into(),
                    name: name.into(),
                    arguments: args.to_string(),
                },
                &profile,
                &root,
                None,
                || {
                    if active.get() {
                        Ok(())
                    } else {
                        Err(io::Error::from(io::ErrorKind::PermissionDenied))
                    }
                },
                &CancelToken::new(),
            )
        };
        for (tool, args) in [
            ("run_command", json!({"command":"true"})),
            ("read_files", json!({"path":"other.txt"})),
            (
                "read_files",
                json!({"reads":[{"path":"allowed/file.txt"},{"path":"other.txt"}]}),
            ),
        ] {
            assert!(matches!(
                run_tool(tool, args),
                ToolRun::RefusedBeforeEntry { .. }
            ));
        }
        let edited = run_tool(
            "edit_file",
            json!({"path":"allowed/file.txt","edits":[{"anchor":"old","content":"reviewed"}]}),
        );
        assert!(
            matches!(
                edited,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "{edited:?}"
        );
        let read = run_tool("read_files", json!({"path":"allowed/file.txt"}));
        assert_eq!(
            read,
            ToolRun::Finished {
                output: "reviewed\n".into(),
                is_error: false
            }
        );
        fs::write(root.join("allowed/second.txt"), "second\n").unwrap();
        let mut batch = json!({"edits":[
            {"path":"allowed/file.txt","anchor":"reviewed","content":"changed"},
            {"path":"allowed/second.txt","anchor":"missing","content":"replacement"},
        ]});
        assert!(matches!(
            run_tool("edit_file", batch.clone()),
            ToolRun::Finished { is_error: true, .. }
        ));
        assert_eq!(
            fs::read_to_string(root.join("allowed/file.txt")).unwrap(),
            "reviewed\n"
        );
        batch["atomic"] = json!(false);
        assert!(matches!(
            run_tool("edit_file", batch),
            ToolRun::Finished { is_error: true, .. }
        ));
        assert_eq!(
            fs::read_to_string(root.join("allowed/file.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("allowed/second.txt")).unwrap(),
            "second\n"
        );
        active.set(false);
        assert!(matches!(
            run_tool(
                "write_file",
                json!({"path":"allowed/file.txt","content":"revoked"})
            ),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        assert_eq!(
            fs::read_to_string(root.join("allowed/file.txt")).unwrap(),
            "changed\n"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
