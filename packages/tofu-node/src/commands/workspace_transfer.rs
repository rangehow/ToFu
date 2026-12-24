//! Verified workspace access on this node's paired link. The local share and
//! the node's own permission switch must both authorize the offered root.
use serde_json::{json, Value};
use tofu_resource_fabric::ResourceId;
#[cfg(target_os = "linux")]
mod execution_stop;

pub(crate) fn run(
    kind: &str,
    id: &str,
    node: &str,
    base: &str,
    credential: &str,
    params: Value,
    stop: crate::util::Stop,
) -> Value {
    let result = execute(kind, id, node, base, credential, params, stop);
    match result {
        Ok(result) => result,
        Err(error) => json!({"error": error}),
    }
}

fn approved_root(
    node: &str,
    root_id: &ResourceId,
    root_path: &str,
    shares: &[Value],
    write: bool,
) -> Result<(), String> {
    let permitted = shares.iter().any(|share| {
        let Some(path) = share["path"].as_str() else {
            return false;
        };
        let name = share["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(path);
        crate::inventory::resources::share_id(node, name) == root_id.as_str()
            && path == root_path
            && (!write || share["read_only"].as_bool() != Some(true))
    });
    if permitted {
        Ok(())
    } else {
        Err("The workspace root is outside this node's approved shares.".into())
    }
}

#[cfg(unix)]
fn read_mutation_body<R: std::io::Read>(
    reader: R,
) -> Result<tofu_resource_fabric::workspace_mutation::FileMutation, String> {
    use std::io::Read;
    let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
    let mut buf = Vec::new();
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| "The workspace mutation body was missing or incomplete.")?;
    if buf.len() > limit {
        return Err("The workspace mutation body exceeds the frame limit.".into());
    }
    serde_json::from_slice(&buf)
        .map_err(|_| "The workspace mutation body was missing or incomplete.".into())
}

#[cfg(unix)]
fn execute(
    kind: &str,
    id: &str,
    node: &str,
    base: &str,
    credential: &str,
    params: Value,
    stop: crate::util::Stop,
) -> Result<Value, String> {
    use std::{
        io::{BufReader, BufWriter},
        os::unix::net::UnixStream,
        path::Path,
    };
    use tofu_resource_fabric::{
        migration::{export_tree, import_tree, transport_tree_version},
        native_workspace::{
            valid_transfer_id, NativeWorkspaceCommand, NativeWorkspaceList,
            NativeWorkspaceMutation, NativeWorkspaceRead, NativeWorkspaceUpload, EXPORT, IMPORT,
            LIST, MUTATE, READ, SEAL_MUTATION, STREAM_PREFIX, UPLOAD_FILE, VERSION,
        },
        workspace_file::WorkspaceReadOperation,
        workspace_mutation::{
            apply_remote_mutation, apply_remote_upload, seal_remote_mutation, MutationTicket,
        },
    };

    if kind == SEAL_MUTATION {
        let ticket: MutationTicket =
            serde_json::from_value(params).map_err(|_| "Invalid workspace mutation ticket.")?;
        let directory = crate::config::config_path().with_extension("workspace-mutations");
        let receipt =
            seal_remote_mutation(&directory, &ticket).map_err(|error| error.to_string())?;
        return Ok(json!(receipt));
    }
    #[cfg(target_os = "linux")]
    if kind == tofu_resource_fabric::native_workspace::CANCEL_EXECUTION {
        let ticket =
            serde_json::from_value(params).map_err(|_| "Invalid workspace execution ticket.")?;
        let directory = crate::config::config_path().with_extension("workspace-mutations");
        let receipt = execution_stop::request(&directory, credential, &ticket)?;
        return Ok(json!(receipt));
    }
    let shares = crate::config::share_roots();
    if kind == tofu_resource_fabric::native_workspace::EXECUTE {
        return execute_command(node, base, credential, params, &shares, stop);
    }
    if kind == UPLOAD_FILE {
        let command: NativeWorkspaceUpload =
            serde_json::from_value(params).map_err(|_| "Invalid workspace upload.")?;
        approved_root(node, &command.root_id, &command.root_path, &shares, true)?;
        command
            .upload
            .mutation
            .ticket
            .validate()
            .map_err(|error| error.to_string())?;
        if !valid_transfer_id(id) || credential.is_empty() {
            return Err("The paired link could not authorize the workspace stream.".into());
        }
        let url = format!("{base}{STREAM_PREFIX}{id}");
        let response = crate::http::get_workspace_stream(&url, credential)?;
        approved_root(
            node,
            &command.root_id,
            &command.root_path,
            &crate::config::share_roots(),
            true,
        )?;
        let directory = crate::config::config_path().with_extension("workspace-mutations");
        let receipt = apply_remote_upload(
            &directory,
            Path::new(&command.root_path),
            command.upload,
            response.into_reader(),
        )
        .map_err(|error| error.to_string())?;
        return Ok(json!(receipt));
    }
    if kind == MUTATE {
        let command: NativeWorkspaceMutation =
            serde_json::from_value(params).map_err(|_| "Invalid workspace mutation.")?;
        approved_root(node, &command.root_id, &command.root_path, &shares, true)?;
        command
            .mutation
            .ticket
            .validate()
            .map_err(|error| error.to_string())?;
        if !valid_transfer_id(id) || credential.is_empty() {
            return Err("The paired link could not authorize the workspace stream.".into());
        }
        let url = format!("{base}{STREAM_PREFIX}{id}");
        let response = crate::http::get_workspace_stream(&url, credential)?;
        let operation = read_mutation_body(response.into_reader())?;
        approved_root(
            node,
            &command.root_id,
            &command.root_path,
            &crate::config::share_roots(),
            true,
        )?;
        let directory = crate::config::config_path().with_extension("workspace-mutations");
        let receipt = apply_remote_mutation(
            &directory,
            Path::new(&command.root_path),
            &command.mutation,
            operation,
        )
        .map_err(|error| error.to_string())?;
        return Ok(json!(receipt));
    }
    if matches!(kind, READ | LIST) {
        let (root_id, root_path, operation) = if kind == READ {
            let command: NativeWorkspaceRead =
                serde_json::from_value(params).map_err(|_| "Invalid workspace file read.")?;
            (
                command.root_id,
                command.root_path,
                WorkspaceReadOperation::File(command.file),
            )
        } else {
            let command: NativeWorkspaceList =
                serde_json::from_value(params).map_err(|_| "Invalid workspace directory query.")?;
            (
                command.root_id,
                command.root_path,
                WorkspaceReadOperation::Directory(command.directory),
            )
        };
        approved_root(node, &root_id, &root_path, &shares, false)?;
        if !valid_transfer_id(id) || credential.is_empty() {
            return Err("The paired link could not authorize the workspace stream.".into());
        }
        let prefix = match operation.read_from(Path::new(&root_path)) {
            Ok(prefix) => prefix,
            Err(error) => return Ok(json!({"file_error": error.to_string()})),
        };
        let url = format!("{base}{STREAM_PREFIX}{id}");
        crate::http::put_workspace_stream(&url, credential, prefix.into_reader())?;
        return Ok(json!({"read": true}));
    }
    let command: NativeWorkspaceCommand =
        serde_json::from_value(params).map_err(|_| "Invalid native workspace command.")?;
    approved_root(
        node,
        &command.root_id,
        &command.root_path,
        &shares,
        kind == IMPORT,
    )?;
    let root = Path::new(&command.root_path);
    let version = if kind == VERSION {
        match transport_tree_version(root) {
            Ok(version) => version,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"missing": true}));
            }
            Err(error) => return Err(error.to_string()),
        }
    } else {
        let expected = command
            .expected
            .ok_or("The workspace version is required.")?;
        if !valid_transfer_id(id) || credential.is_empty() {
            return Err("The paired link could not authorize the workspace stream.".into());
        }
        let url = format!("{base}{STREAM_PREFIX}{id}");
        match kind {
            EXPORT => {
                let (reader, writer) = UnixStream::pair().map_err(|error| error.to_string())?;
                std::thread::scope(|scope| {
                    let producing =
                        scope.spawn(|| export_tree(root, &expected, BufWriter::new(writer)));
                    let sent = crate::http::put_workspace_stream(&url, credential, reader);
                    producing
                        .join()
                        .map_err(|_| "The workspace producer stopped.")?
                        .map_err(|error| error.to_string())?;
                    sent
                })?;
                expected
            }
            IMPORT => {
                let response = crate::http::get_workspace_stream(&url, credential)?;
                import_tree(root, &expected, BufReader::new(response.into_reader()))
                    .map_err(|error| error.to_string())?
            }
            _ => return Err("Unknown native workspace operation.".into()),
        }
    };
    Ok(json!({"version": version}))
}

#[cfg(unix)]
fn execute_command(
    node: &str,
    base: &str,
    credential: &str,
    params: Value,
    shares: &[Value],
    stop: crate::util::Stop,
) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    use std::{
        io,
        path::{Path, PathBuf},
        sync::{mpsc, Arc, Mutex},
    };
    use tofu_resource_fabric::{
        migration::open_workspace_directory,
        workspace_execution::{validate_command, CommandOutput, WorkspaceExecCommand},
        workspace_mutation::{execute_remote_command, seal_remote_mutation, MutationReceipt},
    };

    let command: WorkspaceExecCommand =
        serde_json::from_value(params).map_err(|_| "Invalid workspace command.")?;
    let directory = crate::config::config_path().with_extension("workspace-mutations");
    command
        .operation
        .ticket
        .validate()
        .map_err(|error| error.to_string())?;
    let active = execution_stop::Active::register(credential, &command.operation.ticket)?;
    let prepared = || -> Result<_, String> {
        validate_command(&command.command, command.timeout_seconds)
            .map_err(|error| error.to_string())?;
        command
            .services
            .validate()
            .map_err(|error| error.to_string())?;
        approved_root(node, &command.root_id, &command.root_path, shares, true)?;
        let root = Path::new(&command.root_path);
        let root_fd = open_workspace_directory(root, "").map_err(|error| error.to_string())?;
        let work_fd = open_workspace_directory(root, &command.operation.relative)
            .map_err(|error| error.to_string())?;
        #[cfg(target_os = "linux")]
        let (root_canon, cwd, physical_cwd) = {
            let descriptor_path = |fd: &std::os::fd::OwnedFd| {
                PathBuf::from(format!(
                    "/proc/{}/fd/{}",
                    std::process::id(),
                    fd.as_raw_fd()
                ))
            };
            let root_canon = descriptor_path(&root_fd)
                .canonicalize()
                .map_err(|error| error.to_string())?;
            let cwd = descriptor_path(&work_fd);
            let physical_cwd = cwd.canonicalize().map_err(|error| error.to_string())?;
            (root_canon, cwd, physical_cwd)
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let (root_canon, cwd, physical_cwd) = {
            let _ = &root_fd;
            let root_canon = root.canonicalize().map_err(|error| error.to_string())?;
            let target = if command.operation.relative.is_empty() {
                root_canon.clone()
            } else {
                root_canon.join(&command.operation.relative)
            };
            let physical_cwd = target.canonicalize().map_err(|error| error.to_string())?;
            (root_canon, physical_cwd.clone(), physical_cwd)
        };
        if !physical_cwd.starts_with(&root_canon) || command.command.trim().is_empty() {
            return Err("The command working directory is outside the approved workspace.".into());
        }
        super::project::verify_project_command(&command.command, &physical_cwd, &root_canon)?;
        Ok((cwd, work_fd))
    };
    let (cwd, work_fd) = match prepared() {
        Ok(prepared) => prepared,
        Err(detail) => {
            // A repeat must not pass validation and enter after Home has
            // received a refusal and released its migration lease.
            let sealed = seal_remote_mutation(&directory, &command.operation.ticket)
                .map_err(|error| error.to_string())?;
            let receipt = if sealed == MutationReceipt::NotStarted {
                MutationReceipt::Refused { detail }
            } else {
                sealed
            };
            return Ok(json!({"receipt": receipt}));
        }
    };
    let receipt = execute_remote_command(
        &directory,
        &command.operation.ticket,
        command.stop_receipts,
        || {
            let command_stop = active.stop();
            if command_stop.is_set() || stop.is_set() {
                return Ok(Ok(None));
            }
            let (environment, forwards) = if command.services.is_empty() {
                (Vec::new(), None)
            } else {
                match crate::tcp_forward::bind_command_services(
                    &command.services,
                    base,
                    credential,
                    node,
                ) {
                    Ok((environment, forwards)) => (environment, Some(forwards)),
                    Err(error) => {
                        return Ok(Err(format!(
                            "Could not bind the command's network services: {error}"
                        )))
                    }
                }
            };
            if command_stop.is_set() || stop.is_set() {
                return Ok(Ok(None));
            }
            let (send, receive) = mpsc::channel();
            // Capture bounded live stdout/stderr stream chunks so partial
            // progress is retained even if a command cancels or times out.
            let live_stdout = Arc::new(Mutex::new(String::new()));
            let live_stderr = Arc::new(Mutex::new(String::new()));
            let cb_out = Arc::clone(&live_stdout);
            let cb_err = Arc::clone(&live_stderr);
            let stream_cb: Arc<dyn Fn(&str, String) + Send + Sync> =
                Arc::new(move |stream_name, chunk| {
                    const MAX_LIVE_CAPTURE: usize = 64 * 1024;
                    let target = if stream_name == "stderr" {
                        &cb_err
                    } else {
                        &cb_out
                    };
                    if let Ok(mut buf) = target.lock() {
                        if buf.len() < MAX_LIVE_CAPTURE {
                            let avail = MAX_LIVE_CAPTURE - buf.len();
                            let mut end = chunk.len().min(avail);
                            while end > 0 && !chunk.is_char_boundary(end) {
                                end -= 1;
                            }
                            buf.push_str(&chunk[..end]);
                        }
                    }
                });
            if let Err(error) = super::exec::start_streamed_command_with_cancel(
                &command.command,
                &cwd,
                command.timeout_seconds,
                None,
                &environment,
                stream_cb,
                Box::new(move |result| {
                    let _ = send.send(result);
                }),
                move || command_stop.is_set() || stop.is_set(),
            ) {
                return Ok(Err(error));
            }
            let mut result = receive.recv().map_err(io::Error::other)?;
            drop(forwards);
            if let Some(obj) = result.as_object_mut() {
                if obj
                    .get("stdout")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Ok(buf) = live_stdout.lock() {
                        if !buf.is_empty() {
                            obj.insert("stdout".into(), Value::String(buf.clone()));
                        }
                    }
                }
                if obj
                    .get("stderr")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Ok(buf) = live_stderr.lock() {
                        if !buf.is_empty() {
                            obj.insert("stderr".into(), Value::String(buf.clone()));
                        }
                    }
                }
            }
            if !super::exec::has_terminal_receipt(&result) {
                return Err(io::Error::other(
                    "The command supervisor did not confirm termination.",
                ));
            }
            if let Some(error) = result["error"]
                .as_str()
                .filter(|_| result.get("exit_code").is_none())
            {
                return Ok(Err(error.to_owned()));
            }
            serde_json::from_value::<CommandOutput>(result)
                .map(|output| Ok(Some(output)))
                .map_err(io::Error::other)
        },
    )
    .map_err(|error| error.to_string())?;
    drop(work_fd);
    Ok(json!(receipt))
}

#[cfg(not(unix))]
fn execute(
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: Value,
    _: crate::util::Stop,
) -> Result<Value, String> {
    Err("Native workspace transfer requires a POSIX node.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_resource_fabric::native_workspace::NativeWorkspaceCommand;

    #[test]
    fn native_transfer_checks_exact_share_path_and_local_write_permission() {
        let command = NativeWorkspaceCommand {
            root_id: ResourceId::parse("test.docs").unwrap(),
            root_path: "/srv/docs".into(),
            expected: None,
        };
        let shares = [json!({"name":"docs", "path":"/srv/docs", "read_only":true})];
        assert!(
            approved_root("test", &command.root_id, &command.root_path, &shares, false).is_ok()
        );
        assert!(
            approved_root("test", &command.root_id, &command.root_path, &shares, true).is_err()
        );
        assert!(approved_root(
            "other",
            &command.root_id,
            &command.root_path,
            &shares,
            false
        )
        .is_err());
        let outside = NativeWorkspaceCommand {
            root_path: "/srv/other".into(),
            ..command
        };
        assert!(
            approved_root("test", &outside.root_id, &outside.root_path, &shares, false).is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_mutation_body_rejects_oversized_without_reading_past_limit_plus_one() {
        use std::io::{self, Cursor, Read};
        struct CountingReader<'a, R> {
            inner: R,
            read: &'a mut usize,
        }
        impl<R: Read> Read for CountingReader<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                *self.read += n;
                Ok(n)
            }
        }

        let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
        let prefix = r#"{"kind":"write","content":""#;
        let suffix = r#"","append":false,"overwrite":true}"#;

        let mut exact = Vec::with_capacity(limit);
        exact.extend_from_slice(prefix.as_bytes());
        exact.resize(limit - suffix.len(), b'a');
        exact.extend_from_slice(suffix.as_bytes());
        assert_eq!(exact.len(), limit);
        let mut read_exact = 0usize;
        assert!(read_mutation_body(CountingReader {
            inner: Cursor::new(&exact),
            read: &mut read_exact,
        })
        .is_ok());
        assert_eq!(read_exact, limit);

        let mut oversized = Vec::with_capacity(limit + 4096);
        oversized.extend_from_slice(prefix.as_bytes());
        oversized.resize(limit + 4096 - suffix.len(), b'a');
        oversized.extend_from_slice(suffix.as_bytes());
        let mut read_over = 0usize;
        let Err(err) = read_mutation_body(CountingReader {
            inner: Cursor::new(&oversized),
            read: &mut read_over,
        }) else {
            panic!("oversized mutation body must fail");
        };
        assert_eq!(read_over, limit + 1);
        assert!(err.contains("exceeds"), "expected limit error, got: {err}");
    }
}
