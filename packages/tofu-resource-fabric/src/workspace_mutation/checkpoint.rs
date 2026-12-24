//! The provider's per-binding high-water mark. It is written before touching
//! user files and never expires while the registered provider identity exists.

use super::{FileMutation, MutationReceipt, MutationTicket, RemoteMutation, RemoteUpload};
use crate::workspace_execution::{CommandOutput, WorkspaceExecResult};
use rustix::fs::{flock, open, openat, FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    sequence: u64,
    receipt: MutationReceipt,
}

fn update(
    directory: &Path,
    ticket: &MutationTicket,
    entering: MutationReceipt,
    operation: Option<impl FnOnce() -> io::Result<MutationReceipt>>,
) -> io::Result<MutationReceipt> {
    ticket.validate()?;
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let dir = File::from(open(
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = dir.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The provider workspace receipt directory must be private.",
        ));
    }
    let lock = openat(
        &dir,
        format!("{}.lock", ticket.stream),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let lock_operation = if operation.is_some() {
        FlockOperation::LockExclusive
    } else {
        FlockOperation::NonBlockingLockExclusive
    };
    match flock(&lock, lock_operation) {
        Ok(()) => {}
        Err(error) if error == rustix::io::Errno::WOULDBLOCK => return Ok(MutationReceipt::Busy),
        Err(error) => return Err(error.into()),
    }

    let name = format!("{}.json", ticket.stream);
    match openat(
        &dir,
        &name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file = File::from(fd);
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let limit = crate::network::public_page::MAX_REPLY_BYTES as u64;
            if metadata.len() > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "checkpoint receipt exceeds byte limit",
                ));
            }
            let mut buf = Vec::new();
            file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
            if buf.len() as u64 > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "checkpoint receipt exceeds byte limit",
                ));
            }
            let old: Checkpoint = serde_json::from_slice(&buf).map_err(io::Error::other)?;
            let mut receipt = old.receipt;
            if let MutationReceipt::CommandRunning { boot } = &receipt {
                if machine_boot().is_ok_and(|current| current != *boot) {
                    receipt = MutationReceipt::Unknown;
                } else {
                    // A process can outlive its link or the device agent.
                    return Ok(receipt);
                }
            }
            if old.sequence >= ticket.sequence {
                return Ok(if old.sequence == ticket.sequence {
                    receipt
                } else {
                    MutationReceipt::Unknown
                });
            }
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }

    // Persist the directory entry too, including on a provider's first write.
    let parent = directory
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()?;
    let save = |receipt| -> io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(
            &mut temporary,
            &Checkpoint {
                sequence: ticket.sequence,
                receipt,
            },
        )
        .map_err(io::Error::other)?;
        temporary.flush()?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(directory.join(&name))
            .map_err(|error| error.error)?;
        dir.sync_all()
    };

    let Some(operation) = operation else {
        save(MutationReceipt::NotStarted)?;
        return Ok(MutationReceipt::NotStarted);
    };
    save(entering)?;
    let receipt = operation()?;
    save(receipt.clone())?;
    Ok(receipt)
}

pub fn apply_remote_mutation(
    directory: &Path,
    root: &Path,
    request: &RemoteMutation,
    operation: FileMutation,
) -> io::Result<MutationReceipt> {
    apply_file_effect(directory, &request.ticket, || {
        crate::migration::mutate_file(root, &request.relative, operation)
    })
}

pub fn apply_remote_upload(
    directory: &Path,
    root: &Path,
    request: RemoteUpload,
    input: impl Read,
) -> io::Result<MutationReceipt> {
    apply_file_effect(directory, &request.mutation.ticket, || {
        crate::migration::upload_file(root, &request.mutation.relative, request.file, input)
    })
}

fn apply_file_effect(
    directory: &Path,
    ticket: &MutationTicket,
    apply: impl FnOnce() -> io::Result<String>,
) -> io::Result<MutationReceipt> {
    update(
        directory,
        ticket,
        MutationReceipt::Unknown,
        Some(|| {
            Ok(match apply() {
                Ok(summary) => MutationReceipt::Applied { summary },
                Err(error) => MutationReceipt::Refused {
                    detail: error.to_string(),
                },
            })
        }),
    )
}

/// Wait for an entered attempt or atomically fence a request not yet received.
/// A running-command receipt preserves the fence until the process settles.
pub fn seal_remote_mutation(
    directory: &Path,
    ticket: &MutationTicket,
) -> io::Result<MutationReceipt> {
    update(
        directory,
        ticket,
        MutationReceipt::Unknown,
        None::<fn() -> io::Result<MutationReceipt>>,
    )
}

fn machine_boot() -> io::Result<String> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = boot.trim();
    if boot.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(boot.to_owned())
}

/// Record entry before the supervisor starts. A missing supervisor terminal
/// result keeps the process fence in place, including after an agent restart.
pub fn execute_remote_command(
    directory: &Path,
    ticket: &MutationTicket,
    stop_receipts: bool,
    execute: impl FnOnce() -> io::Result<Result<Option<CommandOutput>, String>>,
) -> io::Result<WorkspaceExecResult> {
    let entering = MutationReceipt::CommandRunning {
        boot: machine_boot()?,
    };
    let mut output = None;
    let receipt = update(
        directory,
        ticket,
        entering,
        Some(|| {
            Ok(match execute()? {
                Ok(Some(result)) => {
                    let cancelled = result.cancelled;
                    output = Some(result);
                    if stop_receipts && cancelled {
                        MutationReceipt::CommandFinished { cancelled }
                    } else {
                        MutationReceipt::Applied {
                            summary: "The command supervisor settled.".into(),
                        }
                    }
                }
                Ok(None) => MutationReceipt::NotStarted,
                Err(detail) => MutationReceipt::Refused { detail },
            })
        }),
    )?;
    Ok(WorkspaceExecResult { receipt, output })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_and_repeated_writes_cannot_cross_the_provider_high_water_mark() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let root = scratch.path().join("root");
        fs::create_dir(&root).unwrap();
        let mut request = RemoteMutation {
            ticket: MutationTicket {
                stream: "a".repeat(32),
                sequence: 1,
            },
            relative: "notes.txt".into(),
        };
        let operation = || FileMutation::Write {
            content: "x".into(),
            append: true,
            overwrite: true,
        };
        assert_eq!(
            seal_remote_mutation(&directory, &request.ticket).unwrap(),
            MutationReceipt::NotStarted
        );
        assert_eq!(
            apply_remote_mutation(&directory, &root, &request, operation()).unwrap(),
            MutationReceipt::NotStarted
        );
        assert!(!root.join("notes.txt").exists());
        request.ticket.sequence = 2;
        let receipt = apply_remote_mutation(&directory, &root, &request, operation()).unwrap();
        assert!(matches!(receipt, MutationReceipt::Applied { .. }));
        assert_eq!(
            seal_remote_mutation(&directory, &request.ticket).unwrap(),
            receipt
        );
        assert_eq!(
            apply_remote_mutation(&directory, &root, &request, operation()).unwrap(),
            receipt
        );
        request.ticket.sequence = 3;
        seal_remote_mutation(&directory, &request.ticket).unwrap();
        request.ticket.sequence = 2;
        assert_eq!(
            apply_remote_mutation(&directory, &root, &request, operation()).unwrap(),
            MutationReceipt::Unknown
        );
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"x");
        assert_eq!(fs::read_dir(directory).unwrap().count(), 2);
    }

    #[test]
    fn an_entered_checkpoint_without_a_terminal_receipt_never_runs_again() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let ticket = MutationTicket {
            stream: "1".repeat(32),
            sequence: 7,
        };
        let attempt = std::panic::catch_unwind(|| {
            let _ = update(
                &directory,
                &ticket,
                MutationReceipt::Unknown,
                Some(|| panic!("worker stopped after entry")),
            );
        });
        assert!(attempt.is_err());
        assert_eq!(
            seal_remote_mutation(&directory, &ticket).unwrap(),
            MutationReceipt::Unknown
        );
        assert_eq!(
            update(
                &directory,
                &ticket,
                MutationReceipt::Unknown,
                Some(|| unreachable!())
            )
            .unwrap(),
            MutationReceipt::Unknown
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_command_has_a_durable_terminal_receipt_without_output() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let ticket = MutationTicket {
            stream: "c".repeat(32),
            sequence: 1,
        };
        let result = execute_remote_command(&directory, &ticket, true, || {
            Ok(Ok(Some(CommandOutput {
                stdout: "temporary output".into(),
                stderr: String::new(),
                exit_code: None,
                timed_out: false,
                cancelled: true,
                truncated: false,
                error: None,
            })))
        })
        .unwrap();
        assert_eq!(
            result.receipt,
            MutationReceipt::CommandFinished { cancelled: true }
        );
        assert!(result.output.is_some());
        let replay = execute_remote_command(&directory, &ticket, true, || unreachable!()).unwrap();
        assert_eq!(replay.receipt, result.receipt);
        assert!(replay.output.is_none());
        assert_eq!(
            seal_remote_mutation(&directory, &ticket).unwrap(),
            result.receipt
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unsettled_command_cannot_be_sealed_on_the_same_machine_boot() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let mut ticket = MutationTicket {
            stream: "2".repeat(32),
            sequence: 1,
        };
        let result = execute_remote_command(&directory, &ticket, true, || {
            Err(io::Error::other("The supervisor receipt went missing."))
        });
        assert!(result.is_err());
        assert!(seal_remote_mutation(&directory, &ticket)
            .unwrap()
            .may_still_change_files());
        ticket.sequence += 1;
        assert!(
            execute_remote_command(&directory, &ticket, true, || unreachable!())
                .unwrap()
                .receipt
                .may_still_change_files()
        );
    }

    #[test]
    fn oversize_checkpoint_json_is_rejected_while_exact_limit_succeeds() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let ticket = MutationTicket {
            stream: "3".repeat(32),
            sequence: 1,
        };
        assert_eq!(
            seal_remote_mutation(&directory, &ticket).unwrap(),
            MutationReceipt::NotStarted
        );
        let path = directory.join(format!("{}.json", ticket.stream));
        let base = serde_json::to_vec(&Checkpoint {
            sequence: 1,
            receipt: MutationReceipt::NotStarted,
        })
        .unwrap();

        let limit = crate::network::public_page::MAX_REPLY_BYTES;
        let mut exact = base.clone();
        exact.resize(limit, b' ');
        fs::write(&path, &exact).unwrap();
        assert_eq!(
            seal_remote_mutation(&directory, &ticket).unwrap(),
            MutationReceipt::NotStarted
        );

        let mut oversize = base;
        oversize.resize(limit + 1, b' ');
        fs::write(&path, &oversize).unwrap();
        let err = seal_remote_mutation(&directory, &ticket)
            .expect_err("oversize checkpoint must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
