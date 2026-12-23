//! Remote workspace transfers over the exact owner-registered SSH connection.
//! Only the installed tofu-fabric helper and approved root are invoked remotely.
use super::{
    copy_verified, export_tree, import_tree, transport_tree_version, tree_version, TreeVersion,
};
use crate::{
    access::SshAccess,
    adapters::{
        ssh::{
            fixed_command, pin_host, run_command_bounded, BoundedRunError, KillOnDropChild,
            PinnedHost, PipeDrain, StdinSource, StreamCapture, CHILD_REAP_GRACE,
        },
        TransportError,
    },
    workspace_file::{validate_limit, WorkspaceReadOperation, HARD_READ_MAX_BYTES},
    workspace_mutation::{
        apply_remote_mutation, apply_remote_upload, seal_remote_mutation, MutationTicket,
        RemoteMutation, RemoteUpload,
    },
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    ffi::OsStr,
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub const WORKSPACE_TRANSPORT: &str = "workspace-transport-v1";
const HELPER: &str = r#"exec tofu-fabric workspace-transport-v1 "$@""#;

#[derive(Clone, Copy)]
enum Operation {
    Version,
    Send,
    Receive,
    Read,
    List,
    Mutate,
    UploadFile,
    SealMutation,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Send => "send",
            Self::Receive => "receive",
            Self::Read => "read",
            Self::List => "list",
            Self::Mutate => "mutate",
            Self::UploadFile => "upload-file",
            Self::SealMutation => "seal-mutation",
        }
    }
}

pub fn endpoint_version(root: &Path, access: Option<&SshAccess>) -> io::Result<TreeVersion> {
    let Some(access) = access else {
        return tree_version(root);
    };
    let pinned = pin(access)?;
    let command = remote(&pinned, Operation::Version, root, None)?;
    run_version_command(
        command,
        Duration::from_secs(u64::from(access.connect_timeout_s)),
    )
}

fn run_version_command(command: Command, timeout: Duration) -> io::Result<TreeVersion> {
    let cap = StreamCapture::Bounded(HARD_READ_MAX_BYTES);
    let reply = run_command_bounded(command, StdinSource::Null, cap, cap, Some(timeout))
        .map_err(BoundedRunError::into_io)?;
    check_status(reply.status)?;
    if reply.stdout_truncated {
        return Err(conflict(
            "The SSH workspace version reply exceeded the size limit.",
        ));
    }
    parse_version(&reply.stdout)
}

fn spawn_receiver_with_drains(
    mut command: Command,
) -> io::Result<(KillOnDropChild, ChildStdin, PipeDrain, PipeDrain)> {
    let mut receiver = KillOnDropChild::new(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let stdout = receiver
        .take_stdout()
        .ok_or_else(|| io::Error::other("piped workspace output unavailable"))?;
    let stdout_drain = PipeDrain::spawn(stdout, Some(HARD_READ_MAX_BYTES))?;
    let stderr = match receiver.take_stderr() {
        Some(stderr) => stderr,
        None => {
            receiver.kill_and_reap();
            stdout_drain.finish_best_effort_by(Instant::now() + CHILD_REAP_GRACE);
            return Err(io::Error::other("piped workspace stderr unavailable"));
        }
    };
    let stderr_drain = match PipeDrain::spawn(stderr, Some(HARD_READ_MAX_BYTES)) {
        Ok(drain) => drain,
        Err(err) => {
            receiver.kill_and_reap();
            stdout_drain.finish_best_effort_by(Instant::now() + CHILD_REAP_GRACE);
            return Err(err);
        }
    };
    let stdin = match receiver.take_stdin() {
        Some(stdin) => stdin,
        None => {
            receiver.kill_and_reap();
            let deadline = Instant::now() + CHILD_REAP_GRACE;
            stdout_drain.finish_best_effort_by(deadline);
            stderr_drain.finish_best_effort_by(deadline);
            return Err(io::Error::other("piped workspace input unavailable"));
        }
    };
    Ok((receiver, stdin, stdout_drain, stderr_drain))
}

fn spawn_sender_with_stderr_drain(
    mut command: Command,
) -> io::Result<(KillOnDropChild, ChildStdout, PipeDrain)> {
    let mut sender = KillOnDropChild::new(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let stderr = sender
        .take_stderr()
        .ok_or_else(|| io::Error::other("piped workspace stderr unavailable"))?;
    let stderr_drain = PipeDrain::spawn(stderr, Some(HARD_READ_MAX_BYTES))?;
    let stdout = match sender.take_stdout() {
        Some(stdout) => stdout,
        None => {
            sender.kill_and_reap();
            stderr_drain.finish_best_effort_by(Instant::now() + CHILD_REAP_GRACE);
            return Err(io::Error::other("piped workspace output unavailable"));
        }
    };
    Ok((sender, stdout, stderr_drain))
}

fn collect_receiver_reply(
    mut receiver: KillOnDropChild,
    stdout_drain: PipeDrain,
    stderr_drain: PipeDrain,
) -> io::Result<(ExitStatus, Vec<u8>, bool)> {
    let status = match receiver.wait() {
        Ok(status) => status,
        Err(err) => {
            let deadline = Instant::now() + CHILD_REAP_GRACE;
            stdout_drain.finish_best_effort_by(deadline);
            stderr_drain.finish_best_effort_by(deadline);
            return Err(err);
        }
    };
    let deadline = Instant::now() + CHILD_REAP_GRACE;
    let stdout_res = stdout_drain.finish_by(deadline);
    stderr_drain.finish_best_effort_by(deadline);
    let (stdout, stdout_truncated) = stdout_res?;
    Ok((status, stdout, stdout_truncated))
}

fn wait_sender_with_drain(
    mut sender: KillOnDropChild,
    stderr_drain: PipeDrain,
) -> io::Result<ExitStatus> {
    let status = sender.wait();
    stderr_drain.finish_best_effort_by(Instant::now() + CHILD_REAP_GRACE);
    status
}

/// Holds the exact registered host key for a workspace operation.
pub struct SshWorkspaceConnection(PinnedHost);

impl SshWorkspaceConnection {
    pub fn prepare(access: &SshAccess) -> io::Result<Self> {
        pin(access).map(Self)
    }

    pub fn command(&self, root: &Path, request: &WorkspaceReadOperation) -> io::Result<Command> {
        validate_limit(request.max_bytes())?;
        let (operation, operand) = match request {
            WorkspaceReadOperation::File(file) => (Operation::Read, serde_json::to_vec(file)),
            WorkspaceReadOperation::Directory(directory) => {
                (Operation::List, serde_json::to_vec(directory))
            }
        };
        let mut command = remote_with_operand(
            &self.0,
            operation,
            root,
            Some(operand.map_err(io::Error::other)?),
        )?;
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        Ok(command)
    }

    pub fn check_status(&self, status: ExitStatus) -> io::Result<()> {
        check_status(status)
    }

    pub fn mutation_command(&self, root: &Path, request: &RemoteMutation) -> io::Result<Command> {
        request.ticket.validate()?;
        let data = serde_json::to_vec(request).map_err(io::Error::other)?;
        let mut command = remote_with_operand(&self.0, Operation::Mutate, root, Some(data))?;
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        Ok(command)
    }

    pub fn upload_command(&self, root: &Path, request: &RemoteUpload) -> io::Result<Command> {
        request.mutation.ticket.validate()?;
        let data = serde_json::to_vec(request).map_err(io::Error::other)?;
        let mut command = remote_with_operand(&self.0, Operation::UploadFile, root, Some(data))?;
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        Ok(command)
    }

    pub fn seal_mutation_command(&self, ticket: &MutationTicket) -> io::Result<Command> {
        ticket.validate()?;
        let data = serde_json::to_vec(ticket).map_err(io::Error::other)?;
        let mut command =
            remote_with_operand(&self.0, Operation::SealMutation, Path::new("/"), Some(data))?;
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        Ok(command)
    }
}

pub fn transfer_verified(
    source: &Path,
    source_ssh: Option<&SshAccess>,
    target: &Path,
    target_ssh: Option<&SshAccess>,
    expected: &TreeVersion,
) -> io::Result<TreeVersion> {
    if source_ssh.is_none() && target_ssh.is_none() {
        return copy_verified(source, target, expected);
    }

    match endpoint_version(target, target_ssh) {
        Ok(installed) if installed == *expected => {
            return if endpoint_version(source, source_ssh)? == *expected {
                Ok(installed)
            } else {
                Err(conflict("The source workspace changed before cutover."))
            };
        }
        Ok(version) if version.files == 0 && version.directories == 0 && version.symlinks == 0 => {}
        Ok(_) => return Err(conflict("The target workspace contains different files.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let installed =
        match (source_ssh, target_ssh) {
            (None, Some(access)) => {
                let source = source.canonicalize()?;
                let pinned = pin(access)?;
                let (receiver, receiver_stdin, stdout_drain, stderr_drain) =
                    spawn_receiver_with_drains(remote(
                        &pinned,
                        Operation::Receive,
                        target,
                        Some(expected),
                    )?)?;
                let sent = export_tree(&source, expected, BufWriter::new(receiver_stdin));
                let (status, stdout, stdout_truncated) =
                    collect_receiver_reply(receiver, stdout_drain, stderr_drain)?;
                if status.code() == Some(44) {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
                if let Err(error) = &sent {
                    if error.kind() == io::ErrorKind::InvalidData {
                        return Err(conflict("The source workspace changed during transfer."));
                    }
                }
                check_status(status)?;
                sent?;
                if stdout_truncated {
                    return Err(conflict("The SSH workspace reply exceeded the size limit."));
                }
                parse_version(&stdout)?
            }
            (Some(access), None) => {
                let target_parent = target.parent().ok_or_else(bad_request)?.canonicalize()?;
                let target = target_parent.join(target.file_name().ok_or_else(bad_request)?);
                let pinned = pin(access)?;
                let (sender, sender_stdout, stderr_drain) = spawn_sender_with_stderr_drain(
                    remote(&pinned, Operation::Send, source, Some(expected))?,
                )?;
                let installed = import_tree(&target, expected, BufReader::new(sender_stdout));
                let status = wait_sender_with_drain(sender, stderr_drain)?;
                match installed {
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        check_status(status)?;
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "The SSH workspace stream ended early.",
                        ));
                    }
                    result => result?,
                }
            }
            (Some(source_access), Some(target_access)) => {
                let source_host = pin(source_access)?;
                let target_host = pin(target_access)?;
                let receiver = remote(&target_host, Operation::Receive, target, Some(expected))?;
                let (mut sender, stream, sender_stderr) = spawn_sender_with_stderr_drain(remote(
                    &source_host,
                    Operation::Send,
                    source,
                    Some(expected),
                )?)?;
                let cap = StreamCapture::Bounded(HARD_READ_MAX_BYTES);
                let reply = match run_command_bounded(
                    receiver,
                    StdinSource::Stdio(Stdio::from(stream)),
                    cap,
                    cap,
                    None,
                )
                .map_err(BoundedRunError::into_io)
                {
                    Ok(reply) => reply,
                    Err(err) => {
                        sender.kill_and_reap();
                        sender_stderr.finish_best_effort_by(Instant::now() + CHILD_REAP_GRACE);
                        return Err(err);
                    }
                };
                let status = wait_sender_with_drain(sender, sender_stderr)?;
                if !status.success() && reply.status.code() == Some(75) {
                    check_status(status)?;
                }
                check_status(reply.status)?;
                if reply.stdout_truncated {
                    return Err(conflict("The SSH workspace reply exceeded the size limit."));
                }
                parse_version(&reply.stdout)?
            }
            (None, None) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "mounted copy requires the local fast path",
                ));
            }
        };
    if &installed != expected {
        return Err(conflict(
            "The receiving node reported a different workspace version.",
        ));
    }
    Ok(installed)
}

pub fn stream_workspace_from(
    source: &Path,
    ssh: Option<&SshAccess>,
    expected: &TreeVersion,
    mut stream: impl Write,
) -> io::Result<()> {
    let Some(ssh) = ssh else {
        return export_tree(&source.canonicalize()?, expected, BufWriter::new(stream));
    };
    let pinned = pin(ssh)?;
    let (sender, mut sender_stdout, stderr_drain) =
        spawn_sender_with_stderr_drain(remote(&pinned, Operation::Send, source, Some(expected))?)?;
    let copied = io::copy(&mut sender_stdout, &mut stream);
    drop(sender_stdout);
    drop(stream);
    let status = wait_sender_with_drain(sender, stderr_drain)?;
    copied?;
    check_status(status)
}

pub fn stream_workspace_to(
    target: &Path,
    ssh: Option<&SshAccess>,
    expected: &TreeVersion,
    mut stream: impl Read,
) -> io::Result<TreeVersion> {
    let Some(ssh) = ssh else {
        let parent = target.parent().ok_or_else(bad_request)?.canonicalize()?;
        let target = parent.join(target.file_name().ok_or_else(bad_request)?);
        return import_tree(&target, expected, BufReader::new(stream));
    };
    let pinned = pin(ssh)?;
    let (receiver, mut receiver_stdin, stdout_drain, stderr_drain) =
        spawn_receiver_with_drains(remote(&pinned, Operation::Receive, target, Some(expected))?)?;
    let copied = io::copy(&mut stream, &mut receiver_stdin);
    drop(receiver_stdin);
    let (status, stdout, stdout_truncated) =
        collect_receiver_reply(receiver, stdout_drain, stderr_drain)?;
    check_status(status)?;
    copied?;
    if stdout_truncated {
        return Err(conflict("The SSH workspace reply exceeded the size limit."));
    }
    parse_version(&stdout)
}

fn pin(access: &SshAccess) -> io::Result<PinnedHost> {
    pin_host(access.clone()).map_err(|error| {
        let detail = match error {
            TransportError::Refused { detail } => detail,
            _ => "The registered SSH host key could not be pinned.".into(),
        };
        io::Error::new(io::ErrorKind::PermissionDenied, detail)
    })
}

fn remote(
    pinned: &PinnedHost,
    op: Operation,
    root: &Path,
    expected: Option<&TreeVersion>,
) -> io::Result<Command> {
    let operand = expected
        .map(serde_json::to_vec)
        .transpose()
        .map_err(io::Error::other)?;
    remote_with_operand(pinned, op, root, operand)
}

fn remote_with_operand(
    pinned: &PinnedHost,
    op: Operation,
    root: &Path,
    operand: Option<Vec<u8>>,
) -> io::Result<Command> {
    let path = root.to_str().ok_or_else(bad_request)?;
    let mut operands = vec![STANDARD.encode(op.as_str()), STANDARD.encode(path)];
    if let Some(data) = operand {
        operands.push(STANDARD.encode(data));
    }
    let args = fixed_command(&pinned.access, HELPER, &operands)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.message))?;
    let mut command = Command::new("ssh");
    command.args(args.argv).stderr(Stdio::null());
    Ok(command)
}

pub fn run_workspace_transport(arguments: Vec<String>) -> std::process::ExitCode {
    let result = run_helper(arguments);
    if let Err(error) = result {
        return std::process::ExitCode::from(match error.kind() {
            io::ErrorKind::NotFound => 44,
            io::ErrorKind::AlreadyExists
            | io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput => 42,
            _ => 75,
        });
    }
    std::process::ExitCode::SUCCESS
}

fn run_helper(arguments: Vec<String>) -> io::Result<()> {
    let home = std::env::var_os("HOME");
    run_helper_with_io(
        arguments,
        home.as_deref(),
        io::stdin().lock(),
        io::stdout().lock(),
    )
}

fn run_helper_with_io(
    arguments: Vec<String>,
    home: Option<&OsStr>,
    input: impl Read,
    output: impl Write,
) -> io::Result<()> {
    let decode = |arg: &str| STANDARD.decode(arg).map_err(|_| bad_request());
    let [op, path, remaining @ ..] = arguments.as_slice() else {
        return Err(bad_request());
    };
    let op = decode(op)?;
    let path = decode(path)?;
    let root = Path::new(std::str::from_utf8(&path).map_err(|_| bad_request())?);
    if !root.is_absolute() {
        return Err(bad_request());
    }
    let mut output = BufWriter::new(output);
    let version = match (op.as_slice(), remaining) {
        (b"version", []) => transport_tree_version(root)?,
        (b"read" | b"list", [request]) => {
            let request = decode(request)?;
            let operation = if op == b"read" {
                WorkspaceReadOperation::File(
                    serde_json::from_slice(&request).map_err(|_| bad_request())?,
                )
            } else {
                WorkspaceReadOperation::Directory(
                    serde_json::from_slice(&request).map_err(|_| bad_request())?,
                )
            };
            io::copy(&mut operation.read_from(root)?.into_reader(), &mut output)?;
            return output.flush();
        }
        (b"send", [version]) => {
            let expected = parse_version(&decode(version)?)?;
            return export_tree(root, &expected, output);
        }
        (b"receive", [version]) => {
            let expected = parse_version(&decode(version)?)?;
            import_tree(root, &expected, input)?
        }
        (b"mutate" | b"upload-file" | b"seal-mutation", [operand]) => {
            let home = home
                .filter(|home| Path::new(home).is_absolute())
                .ok_or_else(|| {
                    io::Error::other("The SSH account has no absolute home directory.")
                })?;
            let directory = Path::new(home).join(".tofu-workspace-mutations");
            let operand = decode(operand)?;
            let receipt = if op == b"mutate" {
                let request = serde_json::from_slice(&operand).map_err(|_| bad_request())?;
                let mut payload = Vec::new();
                input
                    .take(HARD_READ_MAX_BYTES as u64 + 1)
                    .read_to_end(&mut payload)?;
                if payload.len() > HARD_READ_MAX_BYTES {
                    return Err(bad_request());
                }
                let operation = serde_json::from_slice(&payload).map_err(|_| bad_request())?;
                apply_remote_mutation(&directory, root, &request, operation)
                    .map_err(io::Error::other)?
            } else if op == b"upload-file" {
                let request = serde_json::from_slice(&operand).map_err(|_| bad_request())?;
                apply_remote_upload(&directory, root, request, BufReader::new(input))?
            } else {
                let ticket = serde_json::from_slice(&operand).map_err(|_| bad_request())?;
                seal_remote_mutation(&directory, &ticket)?
            };
            serde_json::to_writer(&mut output, &receipt).map_err(io::Error::other)?;
            return output.flush().map_err(io::Error::other);
        }
        _ => return Err(bad_request()),
    };
    serde_json::to_writer(&mut output, &version).map_err(io::Error::other)?;
    output.flush()
}

fn parse_version(bytes: &[u8]) -> io::Result<TreeVersion> {
    let version: TreeVersion = serde_json::from_slice(bytes).map_err(|_| bad_request())?;
    if version.sha256.len() != 64 || !version.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(bad_request());
    }
    Ok(version)
}

fn check_status(status: ExitStatus) -> io::Result<()> {
    match status.code() {
        Some(0) => Ok(()),
        Some(42) => Err(conflict("The registered SSH workspace changed or contains unsupported entries.")),
        Some(44) => Err(io::Error::from(io::ErrorKind::NotFound)),
        Some(127) => Err(io::Error::new(io::ErrorKind::NotConnected, "Install the tofu-fabric workspace transfer helper on the registered SSH node.")),
        _ => Err(io::Error::new(io::ErrorKind::NotConnected, "The SSH workspace operation was interrupted. Check the registered connection and retry.")),
    }
}

fn conflict(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn bad_request() -> io::Error {
    conflict("The workspace transfer received an invalid request or version.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_accepts_64_hex_and_rejects_malformed_digests() {
        let valid = TreeVersion {
            sha256: "0123456789abcdef".repeat(4),
            files: 2,
            directories: 1,
            symlinks: 0,
            bytes: 42,
        };
        let encoded = serde_json::to_vec(&valid).unwrap();
        assert_eq!(parse_version(&encoded).unwrap(), valid);

        let mut bad_len = valid.clone();
        bad_len.sha256 = "abcd".into();
        assert_eq!(
            parse_version(&serde_json::to_vec(&bad_len).unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let mut bad_hex = valid;
        bad_hex.sha256 = "z".repeat(64);
        assert_eq!(
            parse_version(&serde_json::to_vec(&bad_hex).unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            parse_version(b"not-json").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn run_helper_refuses_missing_args_invalid_base64_relative_paths_and_unknown_ops() {
        assert_eq!(
            run_helper(vec![]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            run_helper(vec!["!!!".into(), STANDARD.encode("/tmp")])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            run_helper(vec![
                STANDARD.encode("version"),
                STANDARD.encode("relative/path"),
            ])
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            run_helper(vec![STANDARD.encode("unknown-op"), STANDARD.encode("/tmp"),])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn run_helper_mutate_rejects_payload_exceeding_hard_read_max_bytes() {
        use crate::workspace_file::HARD_READ_MAX_BYTES;
        use crate::workspace_mutation::FileMutation;

        const CHILD_ENV: &str = "TOFU_TEST_TRANSFER_MUTATE_CHILD";
        const ROOT_ENV: &str = "TOFU_TEST_TRANSFER_MUTATE_ROOT";

        if std::env::var_os(CHILD_ENV).is_some() {
            let root = std::env::var(ROOT_ENV).unwrap();
            let request = RemoteMutation {
                ticket: MutationTicket {
                    stream: "a".repeat(32),
                    sequence: 1,
                },
                relative: "note.txt".into(),
            };
            let operand = serde_json::to_vec(&request).unwrap();
            let err = run_helper(vec![
                STANDARD.encode("mutate"),
                STANDARD.encode(root),
                STANDARD.encode(operand),
            ])
            .expect_err("oversized mutate JSON must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&root).unwrap();

        let oversized = serde_json::to_vec(&FileMutation::Write {
            content: "x".repeat(HARD_READ_MAX_BYTES + 128),
            append: false,
            overwrite: true,
        })
        .unwrap();
        assert!(oversized.len() > HARD_READ_MAX_BYTES);

        let module = module_path!().split_once("::").unwrap().1;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, "1")
            .env(ROOT_ENV, &root)
            .env("HOME", &home)
            .args([
                "--exact",
                &format!(
                    "{module}::run_helper_mutate_rejects_payload_exceeding_hard_read_max_bytes"
                ),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&oversized);
        });
        let output = child.wait_with_output().unwrap();
        let _ = writer.join();
        assert!(
            output.status.success(),
            "mutate child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!root.join("note.txt").exists());
    }

    #[test]
    fn endpoint_version_times_out_and_reaps_hanging_ssh_child() {
        use base64::engine::general_purpose::STANDARD_NO_PAD;
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        const CHILD_ENV: &str = "TOFU_TEST_TRANSFER_VERSION_TIMEOUT_CHILD";
        const PID_ENV: &str = "TOFU_TEST_TRANSFER_VERSION_TIMEOUT_PID";
        const PUBKEY_B64: &str =
            "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let known = dir.path().join("known_hosts");
            std::fs::write(&known, format!("hang.test ssh-ed25519 {PUBKEY_B64}\n")).unwrap();
            let raw_key = STANDARD.decode(PUBKEY_B64).unwrap();
            let fp = format!(
                "SHA256:{}",
                STANDARD_NO_PAD.encode(Sha256::digest(&raw_key))
            );
            let access = SshAccess {
                host: "hang.test".into(),
                port: 22,
                user: "dev".into(),
                known_hosts: known.to_string_lossy().into_owned(),
                identity: None,
                host_key_sha256: fp,
                connect_timeout_s: 1,
                proxy_jump: None,
                control_persist_s: Some(0),
            };
            let err = endpoint_version(Path::new("/srv/ws"), Some(&access))
                .expect_err("hanging endpoint_version must time out");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            // Verify reaping BEFORE this child process exits (so PID 1 cannot
            // mask an unreaped zombie).
            let pid_file = std::env::var(PID_ENV).unwrap();
            let raw_pid = std::fs::read_to_string(&pid_file).unwrap();
            let pid =
                rustix::process::Pid::from_raw(raw_pid.trim().parse::<i32>().unwrap()).unwrap();
            assert_eq!(
                rustix::process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH),
                "hanging ssh child pid {} was not killed and reaped",
                pid.as_raw_nonzero()
            );
            return;
        }

        let shim_dir = tempfile::tempdir().unwrap();
        let pid_file = shim_dir.path().join("hang.pid");
        let shim = shim_dir.path().join("ssh");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut paths = vec![shim_dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let module = module_path!().split_once("::").unwrap().1;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, "1")
            .env(PID_ENV, &pid_file)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .args([
                "--exact",
                &format!("{module}::endpoint_version_times_out_and_reaps_hanging_ssh_child"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                            let _ =
                                rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                        }
                    }
                }
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let status = status.expect("endpoint_version hung past connect_timeout_s");
        assert!(status.success(), "child test exited with {status}");
    }

    #[test]
    fn run_helper_mutate_enforces_exact_hard_read_max_bytes_boundary() {
        use crate::workspace_mutation::FileMutation;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&root).unwrap();

        let make_args = |sequence: u64, relative: &str| {
            let request = RemoteMutation {
                ticket: MutationTicket {
                    stream: "b".repeat(32),
                    sequence,
                },
                relative: relative.into(),
            };
            vec![
                STANDARD.encode("mutate"),
                STANDARD.encode(root.to_string_lossy().as_bytes()),
                STANDARD.encode(serde_json::to_vec(&request).unwrap()),
            ]
        };

        // Valid JSON padded with whitespace to HARD_READ_MAX_BYTES + 1 is rejected.
        let mut padded = serde_json::to_vec(&FileMutation::Write {
            content: "hi".into(),
            append: false,
            overwrite: true,
        })
        .unwrap();
        padded.resize(HARD_READ_MAX_BYTES + 1, b' ');
        let mut out = Vec::new();
        let err = run_helper_with_io(
            make_args(1, "padded.txt"),
            Some(home.as_os_str()),
            padded.as_slice(),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!root.join("padded.txt").exists());

        // Exact HARD_READ_MAX_BYTES payload is accepted.
        padded.truncate(HARD_READ_MAX_BYTES);
        let mut out = Vec::new();
        run_helper_with_io(
            make_args(2, "exact.txt"),
            Some(home.as_os_str()),
            padded.as_slice(),
            &mut out,
        )
        .unwrap();
        assert_eq!(std::fs::read(root.join("exact.txt")).unwrap(), b"hi");
    }

    #[test]
    fn run_version_command_rejects_oversized_stdout_and_receiver_drains_concurrently() {
        let kib = (HARD_READ_MAX_BYTES / 1024) + 16;
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("dd if=/dev/zero bs=1024 count={kib} 2>/dev/null"),
        ]);
        let err = run_version_command(cmd, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Receiver emits 128 KiB to stdout and stderr before reading 512 KiB stdin:
        // concurrent PipeDrain avoids deadlock and reports truncation only when over cap.
        let mut receiver_cmd = Command::new("sh");
        receiver_cmd.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=128 2>/dev/null; dd if=/dev/zero bs=1024 count=128 >&2 2>/dev/null; cat >/dev/null",
        ]);
        let (receiver, mut stdin, stdout_drain, stderr_drain) =
            spawn_receiver_with_drains(receiver_cmd).unwrap();
        stdin.write_all(&vec![b'm'; 512 * 1024]).unwrap();
        drop(stdin);
        let (status, stdout, truncated) =
            collect_receiver_reply(receiver, stdout_drain, stderr_drain).unwrap();
        assert!(status.success());
        assert_eq!(stdout.len(), 128 * 1024);
        assert!(!truncated);
    }
}
