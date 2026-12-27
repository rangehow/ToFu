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
#[cfg(unix)]
use tofu_resource_fabric::migration::{FileAccess, FileDurabilityError, ScopedFilesystem};
use tofu_resource_fabric::{workspace_file::FileRead, workspace_mutation::FileMutation};

#[cfg(not(unix))]
use portable_scoped::{FileAccess, FileDurabilityError, ScopedFilesystem};

#[cfg(not(unix))]
mod portable_scoped {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    #[cfg(windows)]
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tofu_resource_fabric::workspace_file::{FilePrefix, FileRead, HARD_READ_MAX_BYTES};
    use tofu_resource_fabric::workspace_mutation::FileMutation;

    static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) enum FileAccess<'a> {
        Read(&'a str),
        Write(&'a str),
        CreateDirectory(&'a str),
    }

    #[derive(Debug)]
    pub(super) struct FileDurabilityError(io::Error);

    impl std::fmt::Display for FileDurabilityError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "The file was published but its directory could not be synced: {}",
                self.0
            )
        }
    }

    impl std::error::Error for FileDurabilityError {}

    pub(super) struct ScopedFilesystem<'a> {
        root: PathBuf,
        authorize: &'a dyn Fn(FileAccess<'_>) -> io::Result<()>,
    }

    struct TempStageGuard {
        path: PathBuf,
        published: bool,
    }

    impl Drop for TempStageGuard {
        fn drop(&mut self) {
            if !self.published {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn invalid(message: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message)
    }

    fn changed() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The file changed during the edit. Read it again before retrying.",
        )
    }

    fn reject_link_or_reparse(meta: &fs::Metadata) -> io::Result<()> {
        if meta.file_type().is_symlink() {
            return Err(invalid(
                "Symlinks are not permitted inside scoped file grants",
            ));
        }
        #[cfg(windows)]
        if (meta.file_attributes() & crate::engine::win32::FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(invalid(
                "Reparse points are not permitted inside scoped file grants",
            ));
        }
        Ok(())
    }

    fn normalize_relative_segments(raw: &str) -> io::Result<(String, Vec<String>)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(invalid("A workspace file path is required."));
        }
        if trimmed.starts_with('/') || trimmed.starts_with('\\') {
            return Err(invalid("Scoped file paths must be relative."));
        }
        let mut segments = Vec::new();
        for part in trimmed.split(['/', '\\']) {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." || part.contains(':') {
                return Err(invalid("Scoped file path escapes the workspace."));
            }
            segments.push(part.to_owned());
        }
        if segments.is_empty() {
            return Err(invalid("A workspace file path is required."));
        }
        let normalized = segments.join("/");
        Ok((normalized, segments))
    }

    fn open_regular_read(target: &Path) -> io::Result<File> {
        tofu_bytes_util::fs_safe::open_regular_nofollow(target).map_err(|err| {
            if tofu_bytes_util::fs_safe::is_nofollow_symlink_error(&err) {
                return invalid("Symlinks and reparse points are not allowed.");
            }
            if tofu_bytes_util::fs_safe::is_nofollow_non_regular_error(&err) {
                return invalid("The workspace path must name a regular file.");
            }
            err
        })
    }

    fn stage_temp_file(parent: &Path, filename: &str) -> io::Result<(File, TempStageGuard)> {
        loop {
            let name = format!(
                ".tofu-workspace-file.{}.{}",
                std::process::id(),
                TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
            );
            if name == filename {
                continue;
            }
            let path = parent.join(&name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok((
                        file,
                        TempStageGuard {
                            path,
                            published: false,
                        },
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    impl<'a> ScopedFilesystem<'a> {
        pub(super) fn open(
            root: &'a Path,
            authorize: &'a dyn Fn(FileAccess<'_>) -> io::Result<()>,
        ) -> io::Result<Self> {
            let canonical = root.canonicalize()?;
            let meta = fs::metadata(&canonical)?;
            if !meta.is_dir() {
                return Err(invalid("The scoped workspace root is not a directory."));
            }
            Ok(Self {
                root: canonical,
                authorize,
            })
        }

        fn resolve_parent(&self, dirs: &[String], create: bool) -> io::Result<PathBuf> {
            let mut current = self.root.clone();
            let mut rel = String::new();
            for segment in dirs {
                if !rel.is_empty() {
                    rel.push('/');
                }
                rel.push_str(segment);
                current.push(segment);
                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        reject_link_or_reparse(&meta)?;
                        if !meta.file_type().is_dir() {
                            return Err(invalid("A scoped path component is not a directory."));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound && create => {
                        (self.authorize)(FileAccess::CreateDirectory(&rel))?;
                        fs::create_dir(&current)?;
                        let meta = fs::symlink_metadata(&current)?;
                        reject_link_or_reparse(&meta)?;
                        if !meta.file_type().is_dir() {
                            return Err(invalid("Created path component is not a directory."));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(current)
        }

        pub(super) fn read_file(&self, request: &FileRead) -> io::Result<FilePrefix> {
            if !(1..=HARD_READ_MAX_BYTES).contains(&request.max_bytes) {
                return Err(invalid("Invalid workspace file read limit."));
            }
            let (rel, segments) = normalize_relative_segments(&request.relative)?;
            (self.authorize)(FileAccess::Read(&rel))?;
            let (dirs, leaf) = segments.split_at(segments.len() - 1);
            let parent = self.resolve_parent(dirs, false)?;
            let file = open_regular_read(&parent.join(&leaf[0]))?;
            let total_bytes = file.metadata()?.len();
            let mut bytes = Vec::new();
            file.take(request.max_bytes as u64)
                .read_to_end(&mut bytes)?;
            (self.authorize)(FileAccess::Read(&rel))?;
            Ok(FilePrefix { total_bytes, bytes })
        }

        pub(super) fn mutate_file(
            &self,
            relative: &str,
            mutation: FileMutation,
        ) -> io::Result<String> {
            let FileMutation::Write {
                content,
                append,
                overwrite,
            } = mutation
            else {
                return Err(invalid("Unsupported scoped file mutation."));
            };
            let (rel, segments) = normalize_relative_segments(relative)?;
            (self.authorize)(FileAccess::Write(&rel))?;
            let (dirs, leaf) = segments.split_at(segments.len() - 1);
            let parent = self.resolve_parent(dirs, true)?;
            let target = parent.join(&leaf[0]);
            let exists = match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    reject_link_or_reparse(&meta)?;
                    if !meta.file_type().is_file() {
                        return Err(invalid("The workspace path must name a regular file."));
                    }
                    if !overwrite && !append {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "file already exists and overwrite is false",
                        ));
                    }
                    true
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                Err(err) => return Err(err),
            };
            let (mut staged, mut guard) = stage_temp_file(&parent, &leaf[0])?;
            if append && exists {
                let mut existing = open_regular_read(&target)?;
                io::copy(&mut existing, &mut staged)?;
            }
            staged.write_all(content.as_bytes())?;
            staged.sync_all()?;
            drop(staged);
            (self.authorize)(FileAccess::Write(&rel))?;
            if let Ok(meta) = fs::symlink_metadata(&target) {
                reject_link_or_reparse(&meta)?;
                if !meta.file_type().is_file() {
                    return Err(invalid("The workspace path must name a regular file."));
                }
            }
            fs::rename(&guard.path, &target)?;
            guard.published = true;
            Ok(format!("wrote {} bytes", content.len()))
        }

        pub(super) fn read_edit_preimage(&self, relative: &str) -> io::Result<Vec<u8>> {
            let (rel, segments) = normalize_relative_segments(relative)?;
            (self.authorize)(FileAccess::Write(&rel))?;
            let (dirs, leaf) = segments.split_at(segments.len() - 1);
            let parent = self.resolve_parent(dirs, false)?;
            let mut file = open_regular_read(&parent.join(&leaf[0]))?;
            let meta = file.metadata()?;
            let bytes = tofu_bytes_util::read_open_regular_bounded(
                &mut file,
                &meta,
                HARD_READ_MAX_BYTES as u64,
            )?;
            (self.authorize)(FileAccess::Write(&rel))?;
            Ok(bytes)
        }

        pub(super) fn replace_edit(
            &self,
            relative: &str,
            previous: &[u8],
            content: &[u8],
        ) -> io::Result<String> {
            let (rel, segments) = normalize_relative_segments(relative)?;
            (self.authorize)(FileAccess::Write(&rel))?;
            let (dirs, leaf) = segments.split_at(segments.len() - 1);
            let parent = self.resolve_parent(dirs, false)?;
            let target = parent.join(&leaf[0]);
            {
                let mut current = open_regular_read(&target)?;
                let current_meta = current.metadata()?;
                let current_bytes = tofu_bytes_util::read_open_regular_bounded(
                    &mut current,
                    &current_meta,
                    HARD_READ_MAX_BYTES as u64,
                )?;
                if current_bytes != previous {
                    return Err(changed());
                }
            }
            let (mut staged, mut guard) = stage_temp_file(&parent, &leaf[0])?;
            staged.write_all(content)?;
            staged.sync_all()?;
            drop(staged);
            (self.authorize)(FileAccess::Write(&rel))?;
            fs::rename(&guard.path, &target)?;
            guard.published = true;
            Ok(format!("wrote {} bytes", content.len()))
        }
    }
}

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
            let Some(path) = paths.first().and_then(Value::as_str) else {
                return refused("write_file requires a scoped path");
            };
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
        _ => refused("The requested file tool is not supported"),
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

    #[cfg(unix)]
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
                output: "   1\tlive reference\n[Showing lines 1-1 of 1]".into(),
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
                output: "   1\treviewed\n[Showing lines 1-1 of 1]".into(),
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
