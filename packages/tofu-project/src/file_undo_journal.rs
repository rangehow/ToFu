//! Undo and redo evidence for a managed replacement in the existing project journal.

use std::fs::File;
use std::io;
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use rustix::fs::{AtFlags, Dir};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::file_write_journal::{
    history_directory, history_session, lock_history_path, publish_json, read_json, HistoryLock,
    MAX_IMAGE_BYTES,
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
    _lock: HistoryLock,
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

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The project undo evidence does not match the retained write",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_write_journal::Replacement;
    use crate::tempdir_guard::TempDirGuard;

    fn commit_write(
        data_root: &Path,
        change_id: &str,
        workspace: &str,
        path: &str,
        previous: &[u8],
        content: &[u8],
    ) -> Value {
        let rep = Replacement {
            change_id,
            root: workspace,
            root_identity: [11, 22],
            path,
            conversation: "conv-u1",
            task: "task-u1",
            previous: Some(previous),
            content,
        };
        let reference = rep.reference();
        let locked = rep.lock(data_root).unwrap();
        locked
            .prepare(&format!(".tofu_atomic_{change_id}"), [100, 200])
            .unwrap();
        locked.commit().unwrap();
        reference
    }

    fn base_quote(
        workspace: &str,
        path: &str,
        write_id: &str,
        command: &str,
        redo_of: Option<String>,
    ) -> UndoQuote {
        UndoQuote {
            owner: 7,
            tenant: None,
            conversation: "conv-u1".into(),
            turn: "turn-1".into(),
            attempt: "att-1".into(),
            task: "task-u1".into(),
            workspace: workspace.into(),
            root_identity: [11, 22],
            path: path.into(),
            write_id: write_id.into(),
            command: command.into(),
            revision: 1,
            redo_of,
        }
    }

    #[test]
    fn undo_and_redo_journal_full_lifecycle_conflict_and_supersede_checks() {
        let dir = TempDirGuard::new("undo-journal-").unwrap();
        let data_root = dir.path();
        let ws = "/repo/undo-ws";
        let path = "src/main.rs";
        let write_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let original_bytes = b"fn main() { println!(\"v1\"); }\n";
        let written_bytes = b"fn main() { println!(\"v2\"); }\n";

        let reference = commit_write(data_root, write_id, ws, path, original_bytes, written_bytes);
        let undo_quote = base_quote(ws, path, write_id, "undo-1", None);

        // Before reserving, no settled receipt or pending reservation exists
        assert_eq!(
            undo_quote
                .read_settled_receipt(data_root, &reference)
                .unwrap(),
            None
        );
        assert_eq!(
            undo_quote
                .read_pending_reservation(data_root, &reference)
                .unwrap(),
            None
        );

        let journal = UndoJournal::open(data_root, undo_quote.clone(), &reference)
            .unwrap()
            .expect("committed write must open in UndoJournal");
        assert!(!journal.superseded);
        assert_eq!(journal.replacement, original_bytes);
        assert!(journal.current_matches(written_bytes));
        assert!(!journal.current_matches(b"externally modified"));
        assert!(!journal.has_other_intent().unwrap());

        // Preparing before reservation is refused
        let stage = format!(".tofu_atomic_{}", journal.operation);
        assert_eq!(
            journal
                .prepare(written_bytes, &stage, [300, 400])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Reserve is idempotent for identical payload and refuses conflicting payload
        let pending = json!({"state": "pending", "command": "undo-1"});
        journal.reserve(&pending).unwrap();
        journal.reserve(&pending).unwrap();
        assert_eq!(
            journal
                .reserve(&json!({"state": "other"}))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            undo_quote
                .read_pending_reservation(data_root, &reference)
                .unwrap(),
            Some(pending)
        );

        // Preparing against externally modified bytes fails closed
        assert_eq!(
            journal
                .prepare(b"tampered", &stage, [300, 400])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Valid prepare -> intent visible -> record_applied rejects wrong bytes/identity, accepts exact match
        journal.prepare(written_bytes, &stage, [300, 400]).unwrap();
        assert!(journal.intent().unwrap().is_some());
        assert_eq!(
            journal
                .record_applied(b"wrong", [300, 400])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            journal
                .record_applied(original_bytes, [999, 999])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let undo_effect = journal.record_applied(original_bytes, [300, 400]).unwrap();
        assert_eq!(undo_effect["ok"], true);
        assert_eq!(undo_effect["undone"], 1);
        let undo_receipt = undo_effect["undoReceipt"].as_str().unwrap().to_owned();
        assert_eq!(undo_receipt, journal.operation);
        // Intent is cleared after application; re-calling record_applied is idempotent
        assert_eq!(journal.intent().unwrap(), None);
        assert_eq!(
            journal.record_applied(original_bytes, [300, 400]).unwrap(),
            undo_effect
        );
        drop(journal);

        assert_eq!(
            undo_quote
                .read_settled_receipt(data_root, &reference)
                .unwrap(),
            Some(undo_effect)
        );

        // Redo authenticates against the undo receipt and restores written_bytes
        let redo_quote = base_quote(ws, path, write_id, "redo-1", Some(undo_receipt.clone()));
        let redo_journal = UndoJournal::open(data_root, redo_quote.clone(), &reference)
            .unwrap()
            .expect("redo must open against retained undo witness");
        assert_eq!(redo_journal.replacement, written_bytes);
        assert_eq!(redo_journal.source_undo_command.as_deref(), Some("undo-1"));
        assert!(redo_journal.current_matches(original_bytes));

        redo_journal
            .reserve(&json!({"state": "pending", "command": "redo-1"}))
            .unwrap();
        let redo_stage = format!(".tofu_atomic_{}", redo_journal.operation);
        redo_journal
            .prepare(original_bytes, &redo_stage, [500, 600])
            .unwrap();
        let redo_effect = redo_journal
            .record_applied(written_bytes, [500, 600])
            .unwrap();
        assert_eq!(
            redo_effect,
            json!({"ok": true, "redone": 1, "failed": 0, "files": [path], "undoReceipt": undo_receipt})
        );
        drop(redo_journal);

        // Mismatched reference or bogus redo_of returns None cleanly
        let bad_redo = base_quote(
            ws,
            path,
            write_id,
            "redo-bad",
            Some("not-a-valid-id".into()),
        );
        assert!(UndoJournal::open(data_root, bad_redo, &reference)
            .unwrap()
            .is_none());

        // A later committed write from a different task on the same path marks the earlier write as superseded
        let write_id_2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let rep2 = Replacement {
            change_id: write_id_2,
            root: ws,
            root_identity: [11, 22],
            path,
            conversation: "conv-u1",
            task: "task-u2",
            previous: Some(written_bytes),
            content: b"v3\n",
        };
        let locked2 = rep2.lock(data_root).unwrap();
        locked2
            .prepare(&format!(".tofu_atomic_{write_id_2}"), [700, 800])
            .unwrap();
        locked2.commit().unwrap();
        let quote_later = base_quote(ws, path, write_id, "undo-2", None);
        let superseded_journal = UndoJournal::open(data_root, quote_later, &reference)
            .unwrap()
            .expect("earlier write still opens when a later task wrote the path");
        assert!(superseded_journal.superseded);
        drop(superseded_journal);

        // Multiple writes from the SAME task/conversation make single-write undo ambiguous and return None
        let write_id_3 = "cccccccccccccccccccccccccccccccc";
        let _ref3 = commit_write(data_root, write_id_3, ws, path, b"v3\n", b"v4\n");
        let ambiguous_quote = base_quote(ws, path, write_id, "undo-3", None);
        assert!(UndoJournal::open(data_root, ambiguous_quote, &reference)
            .unwrap()
            .is_none());
    }
}
