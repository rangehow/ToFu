//! Undo and redo evidence for a managed replacement in the existing project journal.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use rustix::fs::{openat, AtFlags, Dir, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::file_write_journal::{
    history_directory, history_session, lock_history_path, publish_json, MAX_IMAGE_BYTES,
};
use crate::undo_intents_core::{blake2b_256_hex, wi_validate_record, wi_validate_relative_path};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct UndoQuote {
    pub owner: u64,
    pub tenant: Option<String>,
    pub conversation: String,
    pub turn: String,
    pub attempt: String,
    pub task: String,
    pub workspace: String,
    pub root_identity: [u64; 2],
    pub path: String,
    pub write_id: String,
    pub command: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_of: Option<String>,
}

impl UndoQuote {
    fn id(&self) -> io::Result<String> {
        let digest = Sha256::digest(serde_json::to_vec(self)?);
        Ok(hex::encode(&digest[..16]))
    }

    fn matches_write(&self, reference: &Value) -> bool {
        operation_id(&self.write_id)
            && reference["changeId"] == self.write_id
            && reference["path"] == self.path
            && reference["basePath"] == self.workspace
            && reference["rootIdentity"] == json!(self.root_identity)
            && reference["taskId"] == self.task
            && reference["kind"] == "project_file_write"
    }

    /// Return only an exact committed command receipt already present in the
    /// journal. The caller also checks the settled Turn; resume needs the lock.
    pub fn read_settled_receipt(
        &self,
        data_root: &Path,
        reference: &Value,
    ) -> io::Result<Option<Value>> {
        let Some(commands) = self.open_retained_commands(data_root, reference)? else {
            return Ok(None);
        };
        let operation = self.id()?;
        if self.read_reservation(&commands, &operation)?.is_none() {
            return Ok(None);
        }
        self.read_applied(&commands, &operation)
    }

    /// Read the exact pending block from the private command reservation.
    pub fn read_pending_reservation(
        &self,
        data_root: &Path,
        reference: &Value,
    ) -> io::Result<Option<Value>> {
        let Some(commands) = self.open_retained_commands(data_root, reference)? else {
            return Ok(None);
        };
        self.read_reservation(&commands, &self.id()?)
    }

    fn open_retained_commands(
        &self,
        data_root: &Path,
        reference: &Value,
    ) -> io::Result<Option<File>> {
        if !self.matches_write(reference) {
            return Ok(None);
        }
        let access = history_session(data_root, &self.workspace, false)
            .and_then(|session| history_directory(&session, "undo-commands-v1", false));
        match access {
            Ok(commands) => Ok(Some(commands)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_reservation(&self, commands: &File, operation: &str) -> io::Result<Option<Value>> {
        let Some(record) = read_json(commands, &format!("{operation}.json"))? else {
            return Ok(None);
        };
        if record["quote"] != serde_json::to_value(self)? || !record["pending"].is_object() {
            return Err(invalid());
        }
        Ok(Some(record["pending"].clone()))
    }

    fn read_applied(&self, commands: &File, operation: &str) -> io::Result<Option<Value>> {
        let Some(record) = read_json(commands, &format!("{operation}.applied.json"))? else {
            return Ok(None);
        };
        if record["quote"] != serde_json::to_value(self)?
            || record["effect"] != self.effect(operation, record.get("redoWitness").is_some())
        {
            return Err(invalid());
        }
        Ok(Some(record["effect"].clone()))
    }

    fn effect(&self, operation: &str, retaining_redo: bool) -> Value {
        if let Some(source) = &self.redo_of {
            return json!({"ok":true,"redone":1,"failed":0,"files":[self.path],"undoReceipt":source});
        }
        let mut effect = json!({"ok":true,"undone":1,"failed":0,"files":[self.path]});
        if retaining_redo {
            effect["undoReceipt"] = json!(operation);
        }
        effect
    }
}

pub struct UndoJournal {
    pub quote: UndoQuote,
    pub operation: String,
    pub replacement: Vec<u8>,
    pub source_undo_command: Option<String>,
    pub superseded: bool,
    written_digest: String,
    written_bytes: u64,
    _lock: File,
    commands: File,
    intents: File,
}

impl UndoJournal {
    pub fn open(data_root: &Path, quote: UndoQuote, reference: &Value) -> io::Result<Option<Self>> {
        wi_validate_relative_path(&json!(quote.path)).map_err(io::Error::other)?;
        if !quote.matches_write(reference) {
            return Ok(None);
        }
        let (session, lock) = lock_history_path(data_root, &quote.workspace, &quote.path, false)?;
        let records = history_directory(&session, "records", false)?;
        let intents = history_directory(&session, "write-intents-v1", false)?;
        let mut rows = Dir::read_from(&records)?;
        let mut original = None;
        let mut latest_key = String::new();
        while let Some(entry) = rows.read() {
            let entry = entry?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .filter(|name| name.ends_with(".json"))
            else {
                continue;
            };
            let Some(record) = read_json(&records, name)? else {
                continue;
            };
            if record["path"] == quote.path && record["basePath"] == quote.workspace {
                let key = record["journalKey"].as_str().ok_or_else(invalid)?;
                if key > latest_key.as_str() {
                    latest_key = key.to_owned();
                }
            }
            if record["taskId"] != quote.task || record["convId"] != quote.conversation {
                continue;
            }
            if original.is_some()
                || record["changeId"] != quote.write_id
                || record["type"] != "write_file"
                || record["path"] != quote.path
                || record["basePath"] != quote.workspace
                || record["existed"] != true
                || record["originalContentB64"] != true
                || record["postImage"]["kind"] != "content"
                || record["postImage"]["root"] != reference["rootIdentity"]
                || record["postImage"]["digest"] != reference["postDigest"]
                || record["postImage"]["bytes"] != reference["postBytes"]
            {
                return Ok(None);
            }
            original = Some(record);
        }
        let Some(original) = original else {
            return Ok(None);
        };
        let encoded = original["originalContent"].as_str().ok_or_else(invalid)?;
        let preimage = STANDARD.decode(encoded).map_err(io::Error::other)?;
        let written_bytes = reference["postBytes"].as_u64().ok_or_else(invalid)?;
        let written_digest = reference["postDigest"]
            .as_str()
            .ok_or_else(invalid)?
            .to_owned();
        if preimage.len() > MAX_IMAGE_BYTES || written_bytes > MAX_IMAGE_BYTES as u64 {
            return Ok(None);
        }
        let operation = quote.id()?;
        let commands = history_directory(&session, "undo-commands-v1", true)?;
        let (replacement, written_digest, written_bytes, source_undo_command) =
            if let Some(redo_of) = quote.redo_of.as_deref() {
                let Some((source, image)) =
                    redo_witness(&commands, &quote, redo_of, &written_digest, written_bytes)?
                else {
                    return Ok(None);
                };
                (
                    image,
                    blake2b_256_hex(&preimage),
                    preimage.len() as u64,
                    Some(source.command),
                )
            } else {
                (preimage, written_digest, written_bytes, None)
            };

        Ok(Some(Self {
            quote,
            operation,
            replacement,
            source_undo_command,
            superseded: original["journalKey"] != latest_key,
            written_digest,
            written_bytes,
            _lock: lock,
            commands,
            intents,
        }))
    }

    pub fn reservation(&self) -> io::Result<Option<Value>> {
        self.quote.read_reservation(&self.commands, &self.operation)
    }

    pub fn reserve(&self, pending: &Value) -> io::Result<()> {
        if let Some(saved) = self.reservation()? {
            return if saved == *pending {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        let name = format!("{}.json", self.operation);
        self.publish(
            &self.commands,
            &name,
            &json!({"quote":self.quote,"pending":pending}),
        )
    }

    pub fn applied(&self) -> io::Result<Option<Value>> {
        let effect = self.quote.read_applied(&self.commands, &self.operation)?;
        if effect.is_some() {
            self.clear_applied_intent()?;
        }
        Ok(effect)
    }

    pub fn intent(&self) -> io::Result<Option<Value>> {
        let name = format!("{}.json", self.operation);
        let Some(record) = read_json(&self.intents, &name)? else {
            return Ok(None);
        };
        wi_validate_record(&record).map_err(io::Error::other)?;
        if record["changeId"] != self.operation
            || record["state"] != "prepared"
            || record["stageName"] != format!(".tofu_atomic_{}", self.operation)
            || record["basePath"] != self.quote.workspace
            || record["rootPath"] != self.quote.workspace
            || record["path"] != self.quote.path
            || record["rootIdentity"] != json!(self.quote.root_identity)
            || record["convId"] != self.quote.conversation
            || record["taskId"] != self.quote.task
            || record["postDigest"] != blake2b_256_hex(&self.replacement)
            || record["postBytes"] != self.replacement.len()
        {
            return Err(invalid());
        }
        Ok(Some(record))
    }

    pub fn current_matches(&self, current: &[u8]) -> bool {
        current.len() as u64 == self.written_bytes
            && blake2b_256_hex(current) == self.written_digest
    }

    pub fn prepare(&self, previous: &[u8], stage: &str, identity: [u64; 2]) -> io::Result<()> {
        if !self.current_matches(previous) || self.reservation()?.is_none() {
            return Err(invalid());
        }
        let quote = &self.quote;
        let intent = json!({
            "version":1,"state":"prepared","changeId":self.operation,
            "basePath":quote.workspace,"rootPath":quote.workspace,"path":quote.path,
            "stageName":stage,"rootIdentity":quote.root_identity,"stagedIdentity":identity,
            "original":STANDARD.encode(previous),"postBytes":self.replacement.len(),
            "postDigest":blake2b_256_hex(&self.replacement),"convId":quote.conversation,"taskId":quote.task,
        });
        wi_validate_record(&intent).map_err(io::Error::other)?;
        let name = format!("{}.json", self.operation);
        self.publish(&self.intents, &name, &intent)
    }

    pub fn record_applied(&self, current: &[u8], identity: [u64; 2]) -> io::Result<Value> {
        if let Some(effect) = self.applied()? {
            return Ok(effect);
        }
        let Some(intent) = self.intent()? else {
            return Err(invalid());
        };
        if self.reservation()?.is_none()
            || current != self.replacement
            || intent["stagedIdentity"] != json!(identity)
        {
            return Err(invalid());
        }
        let retaining_redo = self.quote.redo_of.is_none();
        let effect = self.quote.effect(&self.operation, retaining_redo);
        let mut record = json!({"quote":self.quote,"effect":effect});
        if retaining_redo {
            let encoded = intent["original"].as_str().ok_or_else(invalid)?;
            let bytes = STANDARD.decode(encoded).map_err(io::Error::other)?;
            if !self.current_matches(&bytes) {
                return Err(invalid());
            }
            let name = redo_image_name(&self.quote.write_id);
            let witness = json!({"writeId":self.quote.write_id,"content":encoded});
            match read_json(&self.commands, &name)? {
                Some(old) if old == witness => {}
                Some(_) => return Err(invalid()),
                None => self.publish(&self.commands, &name, &witness)?,
            }
            record["redoWitness"] = json!(self.quote.write_id);
        }
        let name = format!("{}.applied.json", self.operation);
        self.publish(&self.commands, &name, &record)?;
        self.clear_applied_intent()?;
        Ok(effect)
    }

    fn clear_applied_intent(&self) -> io::Result<()> {
        if self.intent()?.is_some() {
            let name = format!("{}.json", self.operation);
            rustix::fs::unlinkat(&self.intents, name.as_str(), AtFlags::empty())?;
            self.intents.sync_all()?;
        }
        Ok(())
    }

    pub fn has_other_intent(&self) -> io::Result<bool> {
        let own = format!("{}.json", self.operation);
        let mut rows = Dir::read_from(&self.intents)?;
        while let Some(entry) = rows.read() {
            let entry = entry?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .filter(|name| *name != own && name.ends_with(".json"))
            else {
                continue;
            };
            if read_json(&self.intents, name)?
                .is_some_and(|intent| intent["path"] == self.quote.path)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn publish(&self, directory: &File, name: &str, record: &Value) -> io::Result<()> {
        // The per-file lock owns this operation ID. An unlinked temporary can
        // only be residue from a process interrupted before publication.
        let temporary = format!(".record-{}.tmp", self.operation);
        match rustix::fs::unlinkat(directory, temporary.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        publish_json(directory, name, &self.operation, record)
    }
}

/// Read the exact previous inverse from the same per-path journal. The
/// original writer's digest authenticates the bytes retained by that inverse.
fn redo_witness(
    commands: &File,
    quote: &UndoQuote,
    source: &str,
    digest: &str,
    length: u64,
) -> io::Result<Option<(UndoQuote, Vec<u8>)>> {
    if !operation_id(source) {
        return Ok(None);
    }
    let Some(record) = read_json(commands, &format!("{source}.applied.json"))? else {
        return Ok(None);
    };
    let owner: UndoQuote = serde_json::from_value(record["quote"].clone())?;
    let mut expected = quote.clone();
    expected.command.clone_from(&owner.command);
    expected.revision = owner.revision;
    expected.redo_of = None;
    if owner != expected
        || owner.id()? != source
        || record["effect"]
            != json!({"ok":true,"undone":1,"failed":0,"files":[quote.path],"undoReceipt":source})
    {
        return Ok(None);
    }
    if record["redoWitness"] != quote.write_id {
        return Ok(None);
    }
    let Some(witness) = read_json(commands, &redo_image_name(&quote.write_id))? else {
        return Ok(None);
    };
    let Some(encoded) = witness["content"]
        .as_str()
        .filter(|_| witness["writeId"] == quote.write_id)
    else {
        return Ok(None);
    };
    let bytes = STANDARD.decode(encoded).map_err(io::Error::other)?;
    if bytes.len() as u64 != length || blake2b_256_hex(&bytes) != digest {
        return Ok(None);
    }
    Ok(Some((owner, bytes)))
}

fn operation_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn redo_image_name(write_id: &str) -> String {
    format!("{write_id}.redo-image.json")
}

fn read_json(directory: &File, name: &str) -> io::Result<Option<Value>> {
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
        return Err(invalid());
    }
    serde_json::from_reader(file.take((MAX_IMAGE_BYTES * 2) as u64))
        .map(Some)
        .map_err(io::Error::other)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The project undo evidence does not match the retained write",
    )
}
