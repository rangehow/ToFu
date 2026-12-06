//! Undo evidence for a managed file replacement in the existing project journal.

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
    history_directory, lock_history_path, publish_json, MAX_IMAGE_BYTES,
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
}

impl UndoQuote {
    fn id(&self) -> io::Result<String> {
        let digest = Sha256::digest(serde_json::to_vec(self)?);
        Ok(hex::encode(&digest[..16]))
    }
}

pub struct UndoJournal {
    pub quote: UndoQuote,
    pub operation: String,
    pub preimage: Vec<u8>,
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
        if reference["changeId"] != quote.write_id
            || reference["path"] != quote.path
            || reference["basePath"] != quote.workspace
            || reference["rootIdentity"] != json!(quote.root_identity)
            || reference["taskId"] != quote.task
            || reference["kind"] != "project_file_write"
        {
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
        Ok(Some(Self {
            quote,
            operation,
            preimage,
            superseded: original["journalKey"] != latest_key,
            written_digest,
            written_bytes,
            _lock: lock,
            commands,
            intents,
        }))
    }

    pub fn reservation(&self) -> io::Result<Option<Value>> {
        let name = format!("{}.json", self.operation);
        let Some(record) = read_json(&self.commands, &name)? else {
            return Ok(None);
        };
        if record["quote"] != serde_json::to_value(&self.quote)? || !record["pending"].is_object() {
            return Err(invalid());
        }
        Ok(Some(record["pending"].clone()))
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
        let name = format!("{}.applied.json", self.operation);
        let Some(record) = read_json(&self.commands, &name)? else {
            return Ok(None);
        };
        if record["quote"] != serde_json::to_value(&self.quote)?
            || record["effect"] != self.effect()
        {
            return Err(invalid());
        }
        self.clear_applied_intent()?;
        Ok(Some(record["effect"].clone()))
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
            || record["postDigest"] != blake2b_256_hex(&self.preimage)
            || record["postBytes"] != self.preimage.len()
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
            "original":STANDARD.encode(previous),"postBytes":self.preimage.len(),
            "postDigest":blake2b_256_hex(&self.preimage),"convId":quote.conversation,"taskId":quote.task,
        });
        wi_validate_record(&intent).map_err(io::Error::other)?;
        let name = format!("{}.json", self.operation);
        self.publish(&self.intents, &name, &intent)
    }

    pub fn record_applied(&self, current: &[u8], identity: [u64; 2]) -> io::Result<Value> {
        if let Some(effect) = self.applied()? {
            return Ok(effect);
        }
        if self.reservation()?.is_none()
            || current != self.preimage
            || !self
                .intent()?
                .is_some_and(|intent| intent["stagedIdentity"] == json!(identity))
        {
            return Err(invalid());
        }
        let effect = self.effect();
        let name = format!("{}.applied.json", self.operation);
        self.publish(
            &self.commands,
            &name,
            &json!({"quote":self.quote,"effect":effect}),
        )?;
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

    fn effect(&self) -> Value {
        json!({"ok":true,"undone":1,"failed":0,"files":[self.quote.path]})
    }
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
