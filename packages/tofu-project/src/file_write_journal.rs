//! Durable project write intents and immutable modification records for local replacements.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use rustix::fs::{
    flock, linkat, mkdirat, open, openat, renameat_with, statat, unlinkat, AtFlags, Dir,
    FlockOperation, Mode, OFlags, RenameFlags,
};
use rustix::io::Errno;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::modifications_cmd_core::{jl_next_key, mc_validate_records, md5_hex};
use crate::undo_intents_core::{blake2b_256_hex, wi_validate_record, wi_validate_relative_path};

/// Existing project-write history bounds each regular-file image to 512 KiB.
pub const MAX_IMAGE_BYTES: usize = 512 * 1024;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Clone, Copy)]
pub struct Replacement<'a> {
    pub change_id: &'a str,
    pub root: &'a str,
    pub root_identity: [u64; 2],
    pub path: &'a str,
    pub conversation: &'a str,
    pub task: &'a str,
    pub previous: Option<&'a [u8]>,
    pub content: &'a [u8],
}

impl<'a> Replacement<'a> {
    pub fn reference(&self) -> Value {
        json!({
            "kind":"project_file_write","changeId":self.change_id,
            "basePath":self.root,"path":self.path,"taskId":self.task,
            "rootIdentity":self.root_identity,
            "postDigest":blake2b_256_hex(self.content),"postBytes":self.content.len(),
        })
    }

    pub fn lock(self, data_root: &Path) -> io::Result<LockedReplacement<'a>> {
        wi_validate_relative_path(&json!(self.path)).map_err(io::Error::other)?;
        if self
            .previous
            .is_some_and(|bytes| bytes.len() > MAX_IMAGE_BYTES)
            || self.content.len() > MAX_IMAGE_BYTES
        {
            return Err(invalid("File exceeds the project history byte limit"));
        }
        if self.change_id.len() != 32
            || !self
                .change_id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("Invalid project change identity"));
        }
        let (session, lock) = lock_history_path(data_root, self.root, self.path, true)?;
        let intents = child_directory(&session, "write-intents-v1")?;
        let records = child_directory(&session, "records")?;
        let intent_name = format!("{}.json", self.change_id);
        let unpublished = format!("{}.unpublished", self.change_id);
        match statat(&intents, unpublished.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(invalid("The creation operation was already refused")),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let suffix = format!("-{}", intent_name);
        let mut rows = Dir::read_from(&records)?;
        while let Some(row) = rows.read() {
            if row?.file_name().to_bytes().ends_with(suffix.as_bytes()) {
                return Err(invalid(
                    "The project write operation already has a committed record",
                ));
            }
        }
        let mut rows = Dir::read_from(&intents)?;
        while let Some(row) = rows.read() {
            let row = row?;
            let name = row.file_name();
            if !name.to_bytes().ends_with(b".json") {
                continue;
            }
            let entry = match openat(&intents, name, READ_FILE, Mode::empty()) {
                Ok(file) => File::from(file),
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            if !entry.metadata()?.is_file() {
                return Err(invalid("Project write intent is not a regular file"));
            }
            let intent: Value = serde_json::from_reader(entry.take((MAX_IMAGE_BYTES * 2) as u64))
                .map_err(io::Error::other)?;
            wi_validate_record(&intent).map_err(io::Error::other)?;
            if intent["path"] == self.path || intent["changeId"] == self.change_id {
                return Err(invalid(
                    "The project path already has an unresolved write intent",
                ));
            }
        }
        Ok(LockedReplacement {
            replacement: self,
            lock,
            intents,
            records,
            intent_name,
        })
    }
}

/// Exclusive file-history ownership. Drop explicitly releases the advisory
/// lock even if a concurrently started child still holds a duplicate fd.
pub struct HistoryLock(File);

impl HistoryLock {
    fn as_file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for HistoryLock {
    fn drop(&mut self) {
        // A concurrently forked child process can retain a duplicate reference
        // to the same open file description until execve closes CLOEXEC fds.
        // Explicitly unlock the flock before closing so subsequent observers
        // and undo opens never observe a phantom `writer_active` / EAGAIN.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

pub struct LockedReplacement<'a> {
    replacement: Replacement<'a>,
    lock: HistoryLock,
    intents: File,
    records: File,
    intent_name: String,
}

impl LockedReplacement<'_> {
    pub fn prepare(&self, stage_name: &str, staged_identity: [u64; 2]) -> io::Result<()> {
        let write = &self.replacement;
        let intent = json!({
            "version":1,"state":"prepared","changeId":write.change_id,
            "basePath":write.root,"rootPath":write.root,"path":write.path,
            "stageName":stage_name,"rootIdentity":write.root_identity,"stagedIdentity":staged_identity,
            "original":write.previous.map(|bytes| STANDARD.encode(bytes)),"postBytes":write.content.len(),
            "postDigest":blake2b_256_hex(write.content),"convId":write.conversation,"taskId":write.task,
        });
        wi_validate_record(&intent).map_err(io::Error::other)?;
        publish_json(&self.intents, &self.intent_name, write.change_id, &intent)
    }

    /// Preserve the prepared record of a creation the kernel refused to link.
    pub fn archive_unpublished_creation(&self) -> io::Result<()> {
        if self.replacement.previous.is_some() {
            return Err(invalid("Only an unpublished creation can be archived here"));
        }
        let unpublished = format!("{}.unpublished", self.replacement.change_id);
        renameat_with(
            &self.intents,
            self.intent_name.as_str(),
            &self.intents,
            unpublished.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        self.intents.sync_all()
    }

    pub fn commit(mut self) -> io::Result<()> {
        let write = &self.replacement;
        let mut lock_state = Vec::new();
        self.lock
            .as_file_mut()
            .take(1 << 16)
            .read_to_end(&mut lock_state)?;
        let lock_state = serde_json::from_slice(&lock_state).unwrap_or(Value::Null);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let next = jl_next_key(
            &lock_state,
            i64::try_from(now.as_nanos()).map_err(io::Error::other)?,
        );
        self.lock.as_file_mut().seek(SeekFrom::Start(0))?;
        self.lock.as_file_mut().set_len(0)?;
        serde_json::to_writer(self.lock.as_file_mut(), &next["state"])?;
        let key = next["key"]
            .as_str()
            .ok_or_else(|| invalid("Invalid project journal key"))?;
        let existed = write.previous.is_some();
        let record = json!({
            "type":"write_file","path":write.path,"basePath":write.root,"changeId":write.change_id,
            "journalKey":key,"timestamp":now.as_secs_f64(),"convId":write.conversation,
            "taskId":write.task,"existed":existed,"action":if existed {"written"} else {"created"},
            "originalContent":write.previous.map(|bytes| STANDARD.encode(bytes)),"originalContentB64":existed,
            "postImage":{"kind":"content","bytes":write.content.len(),"digest":blake2b_256_hex(write.content),"root":write.root_identity},
        });
        mc_validate_records(std::slice::from_ref(&record)).map_err(io::Error::other)?;
        let name = format!("{key}-{}.json", write.change_id);
        publish_json(&self.records, &name, write.change_id, &record)?;
        unlinkat(&self.intents, self.intent_name.as_str(), AtFlags::empty())?;
        self.intents.sync_all()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationEvidence {
    Committed,
    UnpublishedCreation,
}

/// Inspect the journal for an exact, already authorized writer reference.
fn retained_publication(
    data_root: &Path,
    conversation: &str,
    reference: &Value,
) -> io::Result<Option<PublicationEvidence>> {
    let (Some(change), Some(workspace), Some(relative), Some(task), Some(digest), Some(bytes)) = (
        reference["changeId"].as_str(),
        reference["basePath"].as_str(),
        reference["path"].as_str(),
        reference["taskId"].as_str(),
        reference["postDigest"].as_str(),
        reference["postBytes"].as_u64(),
    ) else {
        return Err(invalid("Invalid project write reference"));
    };
    let root = &reference["rootIdentity"];
    let hex = |value: &str, length| {
        value.len() == length
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    if reference["kind"] != "project_file_write"
        || !hex(change, 32)
        || !hex(digest, 64)
        || bytes > MAX_IMAGE_BYTES as u64
        || !root
            .as_array()
            .is_some_and(|pair| pair.len() == 2 && pair.iter().all(Value::is_u64))
    {
        return Err(invalid("Invalid project write reference"));
    }
    wi_validate_relative_path(&json!(relative)).map_err(|error| invalid(&error.to_string()))?;

    let (session, _lock) = lock_history_path(data_root, workspace, relative, false)?;
    let records = history_directory(&session, "records", false)?;
    let intents = history_directory(&session, "write-intents-v1", false)?;
    let matches = |record: &Value| {
        record["changeId"] == change
            && record["convId"] == conversation
            && record["taskId"] == task
            && record["basePath"] == workspace
            && record["path"] == relative
    };
    let suffix = format!("-{change}.json");
    let mut committed = false;
    let mut entries = Dir::read_from(&records)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        if !entry.file_name().to_bytes().ends_with(suffix.as_bytes()) {
            continue;
        }
        let name = entry.file_name().to_str().map_err(io::Error::other)?;
        let Some(record) = read_json(&records, name)? else {
            continue;
        };
        if committed
            || !matches(&record)
            || record["type"] != "write_file"
            || !name
                .strip_suffix(suffix.as_str())
                .is_some_and(|key| !key.is_empty() && record["journalKey"] == key)
            || record["postImage"]["kind"] != "content"
            || record["postImage"]["bytes"] != bytes
            || record["postImage"]["digest"] != digest
            || record["postImage"]["root"] != *root
        {
            return Err(invalid("Conflicting project write journal record"));
        }
        committed = true;
    }
    if let Some(intent) = read_json(&intents, &format!("{change}.unpublished"))? {
        wi_validate_record(&intent).map_err(|error| invalid(&error.to_string()))?;
        if committed
            || read_json(&intents, &format!("{change}.json"))?.is_some()
            || !matches(&intent)
            || intent["state"] != "prepared"
            || intent.get("original") != Some(&Value::Null)
            || intent["stageName"] != format!(".tofu_atomic_{change}")
            || intent["rootPath"] != workspace
            || intent["rootIdentity"] != *root
            || intent["postBytes"] != bytes
            || intent["postDigest"] != digest
        {
            return Err(invalid("Conflicting unpublished creation evidence"));
        }
        return Ok(Some(PublicationEvidence::UnpublishedCreation));
    }
    Ok(committed.then_some(PublicationEvidence::Committed))
}

/// Canonical inspection outcome for the exact writer reference authenticated by the caller.
pub fn observe_retained_publication(
    data_root: &Path,
    conversation: &str,
    reference: &Value,
) -> (&'static str, &'static str) {
    match retained_publication(data_root, conversation, reference) {
        Ok(Some(PublicationEvidence::Committed)) => ("file_published", "undo_committed"),
        Ok(Some(PublicationEvidence::UnpublishedCreation)) => {
            ("file_not_published", "prepared_file_unpublished")
        }
        Ok(None) => ("unknown", "missing_evidence"),
        Err(error) => match error.kind() {
            io::ErrorKind::WouldBlock => ("unknown", "writer_active"),
            io::ErrorKind::NotFound => ("unknown", "missing_evidence"),
            io::ErrorKind::InvalidData => ("unknown", "evidence_conflict"),
            _ => ("unknown", "evidence_unavailable"),
        },
    }
}

pub(super) fn read_json(directory: &File, name: &str) -> io::Result<Option<Value>> {
    let file = match openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("Project history entry is not a regular file"));
    }
    serde_json::from_reader(file.take((MAX_IMAGE_BYTES * 2) as u64))
        .map(Some)
        .map_err(io::Error::other)
}

pub(super) fn lock_history_path(
    data_root: &Path,
    workspace: &str,
    path: &str,
    create: bool,
) -> io::Result<(File, HistoryLock)> {
    let session = history_session(data_root, workspace, create)?;
    let locks = history_directory(&session, "file-locks", create)?;
    Ok((session, HistoryLock::acquire(&locks, path, create)?))
}

impl HistoryLock {
    /// Join an existing journal from an already-open file-locks directory.
    /// A batch must fail immediately on contention and never create evidence.
    pub fn try_existing(locks: &File, path: &str) -> io::Result<Self> {
        Self::acquire(locks, path, false)
    }

    fn acquire(locks: &File, path: &str, create: bool) -> io::Result<Self> {
        let name = format!("{:x}.lock", Sha256::digest(path.as_bytes()));
        let lock = File::from(openat(
            locks,
            name,
            OFlags::RDWR
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK
                | if create {
                    OFlags::CREATE
                } else {
                    OFlags::empty()
                },
            Mode::RUSR | Mode::WUSR,
        )?);
        if !lock.metadata()?.is_file() {
            return Err(invalid("Project file history lock is not a regular file"));
        }
        flock(
            &lock,
            if create {
                FlockOperation::LockExclusive
            } else {
                FlockOperation::NonBlockingLockExclusive
            },
        )?;
        Ok(Self(lock))
    }
}

pub(super) fn history_session(data_root: &Path, workspace: &str, create: bool) -> io::Result<File> {
    let root = File::from(open(data_root, DIRECTORY, Mode::empty())?);
    let sessions = history_directory(&root, "project_sessions", create)?;
    let id = md5_hex(workspace.as_bytes());
    history_directory(&sessions, &id[..12], create)
}

pub(super) fn history_directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
    if create {
        child_directory(parent, name)
    } else {
        Ok(File::from(openat(parent, name, DIRECTORY, Mode::empty())?))
    }
}

fn child_directory(parent: &File, name: &str) -> io::Result<File> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => parent.sync_all()?,
        Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(File::from(openat(parent, name, DIRECTORY, Mode::empty())?))
}

pub(super) fn publish_json(
    directory: &File,
    name: &str,
    change_id: &str,
    value: &Value,
) -> io::Result<()> {
    let temporary = format!(".record-{change_id}.tmp");
    if statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
        return Err(invalid("The file history entry already exists"));
    }
    let mut file = File::from(openat(
        directory,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| {
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        linkat(
            directory,
            temporary.as_str(),
            directory,
            name,
            AtFlags::empty(),
        )?;
        directory.sync_all()
    })();
    let removed = unlinkat(directory, temporary.as_str(), AtFlags::empty());
    result?;
    removed?;
    directory.sync_all()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;

    fn sample_replacement<'a>(
        change_id: &'a str,
        root: &'a str,
        path: &'a str,
        previous: Option<&'a [u8]>,
        content: &'a [u8],
    ) -> Replacement<'a> {
        Replacement {
            change_id,
            root,
            root_identity: [42, 99],
            path,
            conversation: "conv-1",
            task: "task-1",
            previous,
            content,
        }
    }

    #[test]
    fn replacement_lock_prepare_commit_and_observe_retained_publication_roundtrip() {
        let dir = TempDirGuard::new("write-journal-").unwrap();
        let data_root = dir.path();
        let cid = "0123456789abcdef0123456789abcdef";
        let rep = sample_replacement(cid, "/repo/ws", "src/lib.rs", Some(b"old"), b"new");
        let reference = rep.reference();

        // Before locking/committing, publication evidence is missing
        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &reference),
            ("unknown", "missing_evidence")
        );

        let locked = rep.lock(data_root).unwrap();
        locked
            .prepare(&format!(".tofu_atomic_{cid}"), [1, 2])
            .unwrap();

        // While writer holds the exclusive path lock, observer reports writer_active
        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &reference),
            ("unknown", "writer_active")
        );

        // Committing writes immutable record and removes intent
        locked.commit().unwrap();
        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &reference),
            ("file_published", "undo_committed")
        );

        // Re-locking same change_id is refused as already committed
        let dup_err = match rep.lock(data_root) {
            Ok(_) => panic!("duplicate change_id must be refused"),
            Err(err) => err,
        };
        assert_eq!(dup_err.kind(), io::ErrorKind::InvalidData);
        assert!(dup_err
            .to_string()
            .contains("already has a committed record"));

        // Tampered digest in reference produces evidence_conflict
        let mut tampered = reference.clone();
        tampered["postDigest"] = json!("0".repeat(64));
        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &tampered),
            ("unknown", "evidence_conflict")
        );
    }

    #[test]
    fn unpublished_creation_archiving_and_validation_boundaries_enforced() {
        let dir = TempDirGuard::new("write-journal-unpub-").unwrap();
        let data_root = dir.path();
        let cid = "abcdef0123456789abcdef0123456789";

        // Creation (previous = None) archived as unpublished
        let create = sample_replacement(cid, "/repo/ws", "src/new.rs", None, b"hello");
        let reference = create.reference();
        let locked = create.lock(data_root).unwrap();
        locked
            .prepare(&format!(".tofu_atomic_{cid}"), [7, 8])
            .unwrap();
        locked.archive_unpublished_creation().unwrap();
        drop(locked);

        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &reference),
            ("file_not_published", "prepared_file_unpublished")
        );

        // Re-locking an already-refused creation fails closed
        let retry_err = match create.lock(data_root) {
            Ok(_) => panic!("archived creation must refuse re-lock"),
            Err(err) => err,
        };
        assert_eq!(retry_err.kind(), io::ErrorKind::InvalidData);
        assert!(retry_err.to_string().contains("already refused"));

        // Invalid change_id, oversized image, and unresolved path intent are rejected
        let bad_id = sample_replacement("not-hex", "/repo/ws", "src/x.rs", None, b"a");
        assert_eq!(
            bad_id.lock(data_root).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );

        let huge = vec![b'x'; MAX_IMAGE_BYTES + 1];
        let oversized = sample_replacement(
            "11111111111111111111111111111111",
            "/repo/ws",
            "src/big.rs",
            None,
            &huge,
        );
        assert_eq!(
            oversized.lock(data_root).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );

        // Archiving a replacement (previous = Some) fails closed
        let cid2 = "22222222222222222222222222222222";
        let modify = sample_replacement(cid2, "/repo/ws", "src/mod.rs", Some(b"a"), b"b");
        let locked_mod = modify.lock(data_root).unwrap();
        locked_mod
            .prepare(&format!(".tofu_atomic_{cid2}"), [9, 10])
            .unwrap();
        let arch_err = locked_mod
            .archive_unpublished_creation()
            .expect_err("modify replacement cannot archive as unpublished creation");
        assert_eq!(arch_err.kind(), io::ErrorKind::InvalidData);
        drop(locked_mod);

        // A second change on the same path while the first intent is unresolved is refused
        let cid3 = "33333333333333333333333333333333";
        let competing = sample_replacement(cid3, "/repo/ws", "src/mod.rs", Some(b"a"), b"c");
        let conflict = competing
            .lock(data_root)
            .err()
            .expect("unresolved intent must block");
        assert_eq!(conflict.kind(), io::ErrorKind::InvalidData);
        assert!(conflict.to_string().contains("unresolved write intent"));
    }

    #[test]
    fn existing_history_lock_releases_ownership_even_with_a_duplicate_descriptor() {
        let dir = TempDirGuard::new("existing-history-lock-").unwrap();
        let path = "b.txt";
        let name = format!("{:x}.lock", Sha256::digest(path.as_bytes()));
        let locks = File::open(dir.path()).unwrap();
        let try_lock = || HistoryLock::try_existing(&locks, path);
        assert_eq!(try_lock().err().unwrap().kind(), io::ErrorKind::NotFound);
        File::create(dir.path().join(name)).unwrap();
        let held = try_lock().unwrap();
        let inherited = held.0.try_clone().unwrap();
        assert_eq!(try_lock().err().unwrap().kind(), io::ErrorKind::WouldBlock);
        drop(held);
        let successor = try_lock().unwrap();
        drop(inherited);
        assert_eq!(try_lock().err().unwrap().kind(), io::ErrorKind::WouldBlock);
        drop(successor);
        assert!(try_lock().is_ok());
    }

    #[test]
    fn history_lock_explicitly_unlocks_on_drop_even_when_inherited_fd_remains_open() {
        let dir = TempDirGuard::new("write-journal-unlock-").unwrap();
        let data_root = dir.path();
        let cid = "44444444444444444444444444444444";
        let rep = sample_replacement(cid, "/repo/ws", "src/fork.rs", Some(b"v1"), b"v2");
        let reference = rep.reference();

        let locked = rep.lock(data_root).unwrap();
        // Simulate a concurrently forked child process inheriting a duplicate
        // descriptor to the same open file description prior to execve.
        let inherited = locked.lock.0.try_clone().unwrap();
        locked
            .prepare(&format!(".tofu_atomic_{cid}"), [11, 12])
            .unwrap();
        locked.commit().unwrap();

        // Even while the inherited duplicate fd is still open, explicit flock
        // unlock on Drop guarantees observers immediately see the committed write.
        assert_eq!(
            observe_retained_publication(data_root, "conv-1", &reference),
            ("file_published", "undo_committed")
        );
        drop(inherited);
    }
}
