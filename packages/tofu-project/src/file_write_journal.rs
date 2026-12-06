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

pub struct LockedReplacement<'a> {
    replacement: Replacement<'a>,
    lock: File,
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
        (&mut self.lock)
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
        self.lock.seek(SeekFrom::Start(0))?;
        self.lock.set_len(0)?;
        serde_json::to_writer(&mut self.lock, &next["state"])?;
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
) -> io::Result<(File, File)> {
    let session = history_session(data_root, workspace, create)?;
    let locks = history_directory(&session, "file-locks", create)?;
    let name = format!("{:x}.lock", Sha256::digest(path.as_bytes()));
    let lock = File::from(openat(
        &locks,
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
    Ok((session, lock))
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
