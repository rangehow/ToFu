//! The provider's per-binding high-water mark. It is written before touching
//! user files and never expires while the registered provider identity exists.

use super::{FileMutation, MutationReceipt, MutationTicket, RemoteMutation};
use rustix::fs::{flock, open, openat, FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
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
    operation: Option<impl FnOnce() -> MutationReceipt>,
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
    flock(&lock, FlockOperation::LockExclusive)?;

    let name = format!("{}.json", ticket.stream);
    match openat(
        &dir,
        &name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file = File::from(fd);
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let old: Checkpoint =
                serde_json::from_reader(BufReader::new(file)).map_err(io::Error::other)?;
            if old.sequence >= ticket.sequence {
                return Ok(if old.sequence == ticket.sequence {
                    old.receipt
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
    save(MutationReceipt::Unknown)?;
    let receipt = operation();
    save(receipt.clone())?;
    Ok(receipt)
}

pub fn apply_remote_mutation(
    directory: &Path,
    root: &Path,
    request: &RemoteMutation,
    operation: FileMutation,
) -> io::Result<MutationReceipt> {
    update(
        directory,
        &request.ticket,
        Some(
            || match crate::migration::mutate_file(root, &request.relative, operation) {
                Ok(summary) => MutationReceipt::Applied { summary },
                Err(error) => MutationReceipt::Refused {
                    detail: error.to_string(),
                },
            },
        ),
    )
}

/// Wait for an entered attempt or atomically fence a request not yet received.
/// Any successful return proves that this ticket cannot modify files later.
pub fn seal_remote_mutation(
    directory: &Path,
    ticket: &MutationTicket,
) -> io::Result<MutationReceipt> {
    update(directory, ticket, None::<fn() -> MutationReceipt>)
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
                Some(|| panic!("worker stopped after entry")),
            );
        });
        assert!(attempt.is_err());
        assert_eq!(
            seal_remote_mutation(&directory, &ticket).unwrap(),
            MutationReceipt::Unknown
        );
        assert_eq!(
            update(&directory, &ticket, Some(|| unreachable!())).unwrap(),
            MutationReceipt::Unknown
        );
    }
}
