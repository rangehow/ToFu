//! Crash-consistent single-document metadata stores.
//!
//! Every durable metadata document owned by this crate (merge-queue intents,
//! workspace bindings, path-verification cache, managed-folder manifest,
//! worktree admin metadata) is published with one protocol:
//!
//! 1. write the bytes to a private temporary file in the *same* directory,
//! 2. `flush` and `sync_all` that file,
//! 3. `rename` it over the primary path,
//! 4. `sync_all` the parent directory so the rename itself is durable.
//!
//! Step 4 matters: a rename that is not followed by a directory sync can be
//! lost by a crash, leaving the previous document (or nothing) in place.
//!
//! [`write_document`] additionally refreshes a `<name>.lkg` copy of the same
//! bytes after the primary is durable. That copy is the *last known good*
//! document: when a primary is later found truncated, zero length or not
//! parseable, [`load_document`] quarantines the damaged file as
//! `<name>.corrupt-<timestamp>`, restores the last known good bytes, and
//! appends one structured line to `<name>.recovery.jsonl`. The damaged bytes
//! are therefore never discarded, and the store keeps serving the newest
//! document that was ever published successfully.
//!
//! Which fallback a store uses is decided by its owner:
//!
//! | store | fallback |
//! |---|---|
//! | merge-queue intents | last known good, else empty document |
//! | workspace binding | last known good, else absent binding |
//! | managed-folder manifest | last known good, else unmanaged folder |
//! | path-verification cache | last known good, else empty cache |
//! | discovery journal (append-only JSONL) | valid prefix, damaged bytes quarantined |

use crate::fs_compat::read_regular_nofollow_bounded;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Where a recovered document came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    /// The `<name>.lkg` copy of the last successfully published document.
    LastKnownGood,
    /// No trustworthy copy: the owner's empty but valid state.
    Empty,
    /// Append-only journal: every record before the damaged region.
    ValidPrefix,
}

impl Restored {
    pub fn as_str(self) -> &'static str {
        match self {
            Restored::LastKnownGood => "last-known-good",
            Restored::Empty => "empty",
            Restored::ValidPrefix => "valid-prefix",
        }
    }
}

/// One structured recovery event.
#[derive(Debug, Clone)]
pub struct Recovery {
    pub kind: &'static str,
    pub store: PathBuf,
    pub quarantine: Option<PathBuf>,
    pub restored: Restored,
    pub detail: String,
}

impl Recovery {
    fn to_record(&self) -> Value {
        json!({
            "event": "state.recovered",
            "kind": self.kind,
            "store": self.store.to_string_lossy(),
            "quarantine": self.quarantine.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "restored": self.restored.as_str(),
            "detail": self.detail,
        })
    }
}

/// A loaded document plus the recovery that produced it, when one was needed.
pub struct Loaded<T> {
    pub value: T,
    pub recovery: Option<Recovery>,
}

/// `<name>.lkg` next to `path`.
pub fn last_good_path(path: &Path) -> PathBuf {
    append_suffix(path, ".lkg")
}

/// `<name>.recovery.jsonl` next to `path`.
pub fn diagnostic_path(path: &Path) -> PathBuf {
    append_suffix(path, ".recovery.jsonl")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn unique_suffix() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{seq}-{nanos}", std::process::id())
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "document".to_owned());
    path.with_file_name(format!(".{name}.{}.tmp", unique_suffix()))
}

fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn corrupt_path(path: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let candidate = append_suffix(path, &format!(".corrupt-{stamp}"));
    if !candidate.exists() {
        return candidate;
    }
    append_suffix(path, &format!(".corrupt-{stamp}-{}", unique_suffix()))
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(directory)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Ok(())
    }
}

/// Replace `path` with `bytes` so that a crash leaves either the previous
/// document or the new one, never a partial write.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_mode(path, bytes, 0o600)
}

/// Replace `path` atomically with `bytes`, applying `mode` to the temporary
/// file before renaming it into place (Unix only; ignored on other targets).
pub(crate) fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = parent_of(path);
    fs::create_dir_all(parent)?;
    let temporary = temporary_path(path);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    crate::fs_compat::set_open_mode(&mut opts, mode);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(&temporary)?;
    let flushed = file.write_all(bytes).and_then(|()| {
        if mode != 0o600 {
            crate::fs_compat::set_permissions_mode(&temporary, mode)?;
        }
        file.flush().and_then(|()| file.sync_all())
    });
    drop(file);
    if let Err(error) = flushed {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    // A process that dies between the temporary file's sync and the rename
    // leaves exactly this residue: a complete private temporary file and an
    // untouched primary. Tests arm the interruption to observe that window.
    #[cfg(test)]
    if injected_interruption() {
        // Leave the temporary behind on purpose; a crash does not clean up.
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "injected interruption before rename",
        ));
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    sync_directory(parent)
}

/// Publish a metadata document: atomic replacement plus a last-known-good copy.
pub fn write_document(path: &Path, kind: &'static str, bytes: &[u8]) -> io::Result<()> {
    write_atomic(path, bytes)?;
    // The primary is already durable; a failed redundancy copy must not turn a
    // successful save into an error, but it is still reported.
    if let Err(error) = write_atomic(&last_good_path(path), bytes) {
        record(
            &Recovery {
                kind,
                store: path.to_path_buf(),
                quarantine: None,
                restored: Restored::LastKnownGood,
                detail: format!("last-known-good refresh failed: {error}"),
            }
            .to_record(),
        );
    }
    Ok(())
}

/// Read and validate a metadata document, repairing a damaged primary.
///
/// `parse` returns the owner's validation error text; `empty` is the owner's
/// empty but valid state. A missing file is not corruption: it yields `empty`
/// with no recovery event.
pub fn load_document<T>(
    path: &Path,
    kind: &'static str,
    parse: impl Fn(&[u8]) -> Result<T, String>,
    empty: impl Fn() -> T,
) -> io::Result<Loaded<T>> {
    match read_regular_nofollow_bounded(path, MAX_PAYLOAD_BYTES as u64) {
        Ok(bytes) => match parse(&bytes) {
            Ok(value) => Ok(Loaded {
                value,
                recovery: None,
            }),
            Err(detail) => recover(path, kind, detail, &parse, &empty),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Loaded {
            value: empty(),
            recovery: None,
        }),
        Err(error) => Err(error),
    }
}

fn recover<T>(
    path: &Path,
    kind: &'static str,
    detail: String,
    parse: &impl Fn(&[u8]) -> Result<T, String>,
    empty: &impl Fn() -> T,
) -> io::Result<Loaded<T>> {
    let quarantine = quarantine_document(path)?;
    let last_good = last_good_path(path);
    let (value, restored, detail) =
        match read_regular_nofollow_bounded(&last_good, MAX_PAYLOAD_BYTES as u64) {
            Ok(bytes) => match parse(&bytes) {
                Ok(value) => {
                    // Put the trusted bytes back so the next load is clean.
                    write_atomic(path, &bytes)?;
                    (value, Restored::LastKnownGood, detail)
                }
                Err(_) => {
                    let _ = quarantine_document(&last_good);
                    (
                        empty(),
                        Restored::Empty,
                        format!("{detail}; last-known-good unreadable"),
                    )
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (
                empty(),
                Restored::Empty,
                format!("{detail}; last-known-good missing"),
            ),
            Err(error) => {
                let _ = quarantine_document(&last_good);
                (
                    empty(),
                    Restored::Empty,
                    format!("{detail}; last-known-good unreadable: {error}"),
                )
            }
        };
    let recovery = Recovery {
        kind,
        store: path.to_path_buf(),
        quarantine: quarantine.clone(),
        restored,
        detail,
    };
    record(&recovery.to_record());
    Ok(Loaded {
        value,
        recovery: Some(recovery),
    })
}

/// Move a damaged document aside under a timestamped name. The bytes are
/// preserved; nothing is deleted.
pub fn quarantine_document(path: &Path) -> io::Result<Option<PathBuf>> {
    let target = corrupt_path(path);
    match fs::rename(path, &target) {
        Ok(()) => {
            sync_directory(parent_of(path))?;
            Ok(Some(target))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Keep the damaged bytes but leave the journal in place: append-only journals
/// are repaired by replaying their valid prefix, so the copy is evidence while
/// the original continues to be appended to.
pub fn quarantine_copy(
    path: &Path,
    kind: &'static str,
    restored: Restored,
    detail: &str,
) -> io::Result<Option<PathBuf>> {
    let bytes = match read_regular_nofollow_bounded(path, MAX_PAYLOAD_BYTES as u64) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let target = corrupt_path(path);
    write_atomic(&target, &bytes)?;
    let recovery = Recovery {
        kind,
        store: path.to_path_buf(),
        quarantine: Some(target.clone()),
        restored,
        detail: detail.to_owned(),
    };
    record(&recovery.to_record());
    Ok(Some(target))
}

/// Report one recovery event owned by a caller that performed the repair
/// itself (for example an append-only journal trimmed to its valid prefix).
pub fn report(
    kind: &'static str,
    store: &Path,
    quarantine: Option<PathBuf>,
    restored: Restored,
    detail: impl Into<String>,
) {
    record(
        &Recovery {
            kind,
            store: store.to_path_buf(),
            quarantine,
            restored,
            detail: detail.into(),
        }
        .to_record(),
    );
}

/// Append one structured recovery event. Diagnostics are advisory: a store
/// that cannot write one still reports the recovery to its caller.
pub fn record(record: &Value) {
    let Some(store) = record.get("store").and_then(Value::as_str) else {
        return;
    };
    let path = diagnostic_path(Path::new(store));
    let mut line = record.to_string();
    line.push('\n');
    let write = || -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        crate::fs_compat::set_open_mode(&mut opts, 0o600);
        let mut file = opts.open(&path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()
    };
    let _ = write();
}

/// Every recovery event recorded for `path`, oldest first. Unreadable lines are
/// skipped, so a damaged diagnostic log never hides later events.
pub fn recovery_records(path: &Path) -> Vec<Value> {
    let Ok(bytes) = read_regular_nofollow_bounded(&diagnostic_path(path), MAX_PAYLOAD_BYTES as u64)
    else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

#[cfg(test)]
pub(crate) mod fault {
    use std::cell::Cell;

    thread_local! {
        /// Thread-local on purpose: one test may interrupt its own publication
        /// while sibling tests keep publishing on their own threads.
        static INTERRUPT_BEFORE_RENAME: Cell<bool> = const { Cell::new(false) };
    }

    /// Arm a one-shot interruption between the temporary file's sync and the
    /// rename: the exact window a crash leaves the store in.
    pub fn interrupt_before_rename() {
        INTERRUPT_BEFORE_RENAME.with(|armed| armed.set(true));
    }

    pub(super) fn take() -> bool {
        INTERRUPT_BEFORE_RENAME.with(|armed| armed.replace(false))
    }
}

#[cfg(test)]
fn injected_interruption() -> bool {
    fault::take()
}

#[cfg(all(test, unix))]
pub(crate) fn run_nonblocking_fifo<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use rustix::fs::{open, Mode, OFlags};
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(val) => {
            let _ = handle.join();
            val
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            panic!("{label}: worker thread panicked on FIFO");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Unblock a stuck blocking O_RDONLY open(2) before failing the test.
            let unblock = |p: &Path| {
                let _ = open(
                    p,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
            };
            unblock(fifo);
            if let (Some(parent), Some(name)) =
                (fifo.parent(), fifo.file_name().and_then(|n| n.to_str()))
            {
                let prefix = format!("{name}.");
                if let Ok(rd) = fs::read_dir(parent) {
                    for entry in rd.flatten() {
                        if entry.file_name().to_string_lossy().starts_with(&prefix) {
                            unblock(&entry.path());
                        }
                    }
                }
            }
            let _ = handle.join();
            panic!("{label}: blocked on FIFO");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-state-file-{label}-{}-{}",
                std::process::id(),
                unique_suffix()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> PathBuf {
            self.0.join("queue.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn document(records: &[&str]) -> Vec<u8> {
        let mut map = Map::new();
        for name in records {
            map.insert((*name).to_owned(), json!({"branch": name}));
        }
        serde_json::to_vec(&json!({"version": 1, "records": Value::Object(map)})).unwrap()
    }

    fn parse(bytes: &[u8]) -> Result<Value, String> {
        let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if !value.is_object() || !value.get("records").is_some_and(Value::is_object) {
            return Err("unexpected document shape".into());
        }
        Ok(value)
    }

    fn empty() -> Value {
        json!({"version": 1, "records": {}})
    }

    fn load(path: &Path) -> Loaded<Value> {
        load_document(path, "test-store", parse, empty).unwrap()
    }

    fn names(value: &Value) -> Vec<String> {
        let mut names: Vec<String> = value["records"]
            .as_object()
            .expect("records object")
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }

    fn store_files(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    fn quarantined(dir: &Path) -> Vec<String> {
        store_files(dir)
            .into_iter()
            .filter(|name| name.contains(".corrupt-"))
            .collect()
    }

    fn prompts(dir: &Path) -> Vec<String> {
        store_files(dir)
            .into_iter()
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn a_write_interrupted_before_the_rename_keeps_the_previous_document() {
        let scratch = Scratch::new("interrupt");
        let store = scratch.store();
        write_document(&store, "test-store", &document(&["alpha", "beta"])).unwrap();

        fault::interrupt_before_rename();
        let interrupted = write_document(&store, "test-store", &document(&["gamma"]));
        assert_eq!(
            interrupted.unwrap_err().kind(),
            io::ErrorKind::Interrupted,
            "the injected interruption must abort the publication"
        );

        // The interrupted write left a private temporary behind and never
        // touched the primary document.
        assert_eq!(prompts(&scratch.0).len(), 1);
        let loaded = load(&store);
        assert_eq!(names(&loaded.value), vec!["alpha", "beta"]);
        assert!(
            loaded.recovery.is_none(),
            "an intact primary needs no recovery"
        );

        // A later write publishes normally and the stale temporary is ignored.
        write_document(&store, "test-store", &document(&["gamma"])).unwrap();
        assert_eq!(names(&load(&store).value), vec!["gamma"]);
    }

    #[test]
    fn truncation_at_three_byte_positions_restores_the_last_known_good_records() {
        let complete = document(&["alpha", "beta"]);
        let positions = [complete.len() / 3, complete.len() / 2, complete.len() - 1];
        for (index, position) in positions.iter().enumerate() {
            let scratch = Scratch::new(&format!("truncate-{index}"));
            let store = scratch.store();
            write_document(&store, "test-store", &complete).unwrap();
            let truncated = complete[..*position].to_vec();
            write_atomic(&store, &truncated).unwrap();

            let loaded = load(&store);
            assert_eq!(
                names(&loaded.value),
                vec!["alpha", "beta"],
                "truncated at byte {position} of {}",
                complete.len()
            );
            let recovery = loaded.recovery.expect("a truncated document is a recovery");
            assert_eq!(recovery.restored, Restored::LastKnownGood);
            let quarantine = recovery.quarantine.expect("damaged bytes are preserved");
            assert_eq!(fs::read(&quarantine).unwrap(), truncated);
            assert_eq!(
                names(&serde_json::from_slice::<Value>(&fs::read(&store).unwrap()).unwrap()),
                vec!["alpha", "beta"],
                "the primary is restored from the last known good copy"
            );
            assert_eq!(
                recovery_records(&store).len(),
                1,
                "one recovery event per damaged document"
            );
        }
    }

    #[test]
    fn a_zero_length_document_falls_back_to_the_last_known_good_document() {
        let scratch = Scratch::new("empty");
        let store = scratch.store();
        write_document(&store, "test-store", &document(&["alpha"])).unwrap();
        write_atomic(&store, b"").unwrap();

        let loaded = load(&store);
        assert_eq!(names(&loaded.value), vec!["alpha"]);
        let recovery = loaded.recovery.unwrap();
        assert_eq!(recovery.restored, Restored::LastKnownGood);
        assert_eq!(fs::read(recovery.quarantine.unwrap()).unwrap(), b"");
    }

    #[test]
    fn a_zero_length_document_without_a_last_known_good_copy_yields_the_empty_state() {
        let scratch = Scratch::new("empty-no-lkg");
        let store = scratch.store();
        write_atomic(&store, b"").unwrap();

        let loaded = load(&store);
        assert!(names(&loaded.value).is_empty());
        let recovery = loaded.recovery.unwrap();
        assert_eq!(recovery.restored, Restored::Empty);
        assert!(fs::read(recovery.quarantine.unwrap()).unwrap().is_empty());
        assert_eq!(recovery_records(&store).len(), 1);
    }

    #[test]
    fn a_damaged_last_known_good_copy_is_quarantined_too() {
        let scratch = Scratch::new("both-damaged");
        let store = scratch.store();
        write_document(&store, "test-store", &document(&["alpha"])).unwrap();
        write_atomic(&store, b"{not json").unwrap();
        write_atomic(&last_good_path(&store), b"{also not json").unwrap();

        let loaded = load(&store);
        assert!(names(&loaded.value).is_empty());
        assert_eq!(loaded.recovery.unwrap().restored, Restored::Empty);
        assert_eq!(
            quarantined(&scratch.0).len(),
            2,
            "both damaged files stay on disk: {:?}",
            store_files(&scratch.0)
        );
    }

    #[test]
    fn a_missing_document_is_the_empty_state_without_a_recovery_event() {
        let scratch = Scratch::new("missing");
        let loaded = load(&scratch.store());
        assert!(names(&loaded.value).is_empty());
        assert!(loaded.recovery.is_none());
        assert!(recovery_records(&scratch.store()).is_empty());
    }

    #[test]
    fn concurrent_writers_leave_one_complete_document() {
        use std::sync::Arc;
        let scratch = Scratch::new("concurrent");
        let store = Arc::new(scratch.store());
        let mut handles = Vec::new();
        for writer in 0..8 {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                let own: Vec<String> = (0..12)
                    .map(|record| format!("writer{writer}-record{record}"))
                    .collect();
                let names: Vec<&str> = own.iter().map(String::as_str).collect();
                let bytes = document(&names);
                for _ in 0..10 {
                    write_document(&store, "test-store", &bytes).unwrap();
                    let loaded = load(&store);
                    // Any observation is one complete document, never a mixture.
                    assert_eq!(names_len(&loaded.value), 12);
                    assert!(driver_is_single_writer(&loaded.value));
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let loaded = load(&store);
        assert_eq!(names_len(&loaded.value), 12);
        assert!(driver_is_single_writer(&loaded.value));
        assert!(prompts(&scratch.0).is_empty(), "no temporary may survive");
    }

    fn names_len(value: &Value) -> usize {
        names(value).len()
    }

    fn driver_is_single_writer(value: &Value) -> bool {
        let names = names(value);
        let prefix = names[0].split('-').next().unwrap_or_default().to_owned();
        names.iter().all(|name| name.starts_with(&prefix))
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_and_fifo_rejected_across_state_file_reads() {
        use crate::fs_compat::make_fifo;
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new("nf");
        let real = scratch.0.join("real.json");
        fs::write(&real, document(&["secret"])).unwrap();

        let sym_store = scratch.0.join("sym.json");
        symlink(&real, &sym_store).unwrap();
        let err = load_document(&sym_store, "test-store", parse, empty)
            .err()
            .expect("symlinked store must fail");
        assert_ne!(err.kind(), io::ErrorKind::NotFound);

        let fifo_store = scratch.0.join("fifo.json");
        make_fifo(&fifo_store);
        let fs_path = fifo_store.clone();
        assert!(run_nonblocking_fifo(&fifo_store, "load_document", move || {
            load_document(&fs_path, "test-store", parse, empty)
        })
        .is_err());

        let q_sym = scratch.0.join("q-sym.jsonl");
        symlink(&real, &q_sym).unwrap();
        assert!(quarantine_copy(&q_sym, "test-store", Restored::ValidPrefix, "bad").is_err());

        let q_fifo = scratch.0.join("q-fifo.jsonl");
        make_fifo(&q_fifo);
        let qf_path = q_fifo.clone();
        assert!(run_nonblocking_fifo(&q_fifo, "quarantine_copy", move || {
            quarantine_copy(&qf_path, "test-store", Restored::ValidPrefix, "bad")
        })
        .is_err());

        let rec_store = scratch.0.join("rec.json");
        let real_diag = scratch.0.join("real-diag.jsonl");
        fs::write(&real_diag, "{\"event\":\"state.recovered\"}\n").unwrap();
        let diag = diagnostic_path(&rec_store);
        symlink(&real_diag, &diag).unwrap();
        assert!(recovery_records(&rec_store).is_empty());
        fs::remove_file(&diag).unwrap();
        make_fifo(&diag);
        let rs_path = rec_store.clone();
        assert!(run_nonblocking_fifo(&diag, "recovery_records", move || {
            recovery_records(&rs_path)
        })
        .is_empty());

        let lkg_sym_scratch = Scratch::new("lkg-sym");
        let lkg_sym_store = lkg_sym_scratch.store();
        write_atomic(&lkg_sym_store, b"{corrupt").unwrap();
        symlink(&real, last_good_path(&lkg_sym_store)).unwrap();
        let loaded = load(&lkg_sym_store);
        assert!(names(&loaded.value).is_empty());
        let rec = loaded.recovery.expect("recovery expected");
        assert_eq!(rec.restored, Restored::Empty);
        assert!(
            rec.detail.contains("last-known-good unreadable:"),
            "{}",
            rec.detail
        );
        assert_eq!(fs::read(&real).unwrap(), document(&["secret"]));

        let lkg_fifo_scratch = Scratch::new("lkg-fifo");
        let lkg_fifo_store = lkg_fifo_scratch.store();
        write_atomic(&lkg_fifo_store, b"{corrupt").unwrap();
        let lkg_fifo = last_good_path(&lkg_fifo_store);
        make_fifo(&lkg_fifo);
        let lfs_path = lkg_fifo_store.clone();
        let loaded_fifo = run_nonblocking_fifo(&lkg_fifo, "recover lkg fifo", move || {
            load_document(&lfs_path, "test-store", parse, empty).unwrap()
        });
        assert!(names(&loaded_fifo.value).is_empty());
        let rec_fifo = loaded_fifo.recovery.expect("recovery expected");
        assert_eq!(rec_fifo.restored, Restored::Empty);
        assert!(
            rec_fifo.detail.contains("last-known-good unreadable:"),
            "{}",
            rec_fifo.detail
        );
    }

    #[test]
    fn oversized_rejected_across_state_file_reads() {
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let over = MAX_PAYLOAD_BYTES + 1;
        let scratch = Scratch::new("sz");
        let store = scratch.store();
        let mut big = document(&["alpha"]);
        big.resize(over, b' ');
        fs::write(&store, &big).unwrap();

        let err = load_document(&store, "test-store", parse, empty)
            .err()
            .expect("oversized store must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum size"), "{err}");

        let q_err = quarantine_copy(&store, "test-store", Restored::ValidPrefix, "bad")
            .expect_err("oversized quarantine_copy must fail");
        assert_eq!(q_err.kind(), io::ErrorKind::InvalidData);

        let lkg_scratch = Scratch::new("lkg-sz");
        let lkg_store = lkg_scratch.store();
        write_atomic(&lkg_store, b"{corrupt").unwrap();
        fs::write(last_good_path(&lkg_store), &big).unwrap();
        let loaded = load(&lkg_store);
        assert!(names(&loaded.value).is_empty());
        let rec = loaded.recovery.expect("recovery expected");
        assert_eq!(rec.restored, Restored::Empty);
        assert!(
            rec.detail.contains("exceeds maximum size"),
            "{}",
            rec.detail
        );
        assert_eq!(quarantined(&lkg_scratch.0).len(), 2);

        big.clear();
        big.extend_from_slice(br#"{"event":"state.recovered"}"#);
        big.resize(over - 1, b' ');
        big.push(b'\n');
        fs::write(diagnostic_path(&store), &big).unwrap();
        assert!(recovery_records(&store).is_empty());
    }

    #[test]
    fn recover_reads_last_good_once_and_preserves_parity() {
        let scratch = Scratch::new("single-read");
        let store = scratch.store();
        let lkg = last_good_path(&store);
        write_atomic(&store, b"{bad").unwrap();
        write_atomic(&lkg, b"{bad-lkg").unwrap();

        let lkg_for_parse = lkg.clone();
        let loaded = load_document(
            &store,
            "test-store",
            move |bytes| {
                if bytes == b"{bad-lkg" {
                    let _ = fs::remove_file(&lkg_for_parse);
                }
                Err("bad".into())
            },
            empty,
        )
        .unwrap();
        assert!(names(&loaded.value).is_empty());
        let rec = loaded.recovery.expect("recovery expected");
        assert_eq!(rec.restored, Restored::Empty);
        assert_eq!(
            rec.detail, "bad; last-known-good unreadable",
            "recover must not re-read last_good after parse failure"
        );

        let missing_scratch = Scratch::new("parity-missing");
        let missing_store = missing_scratch.store();
        write_atomic(&missing_store, b"{bad").unwrap();
        let missing_loaded = load_document(
            &missing_store,
            "test-store",
            |_| Err::<Value, String>("bad".into()),
            empty,
        )
        .unwrap();
        assert_eq!(
            missing_loaded.recovery.unwrap().detail,
            "bad; last-known-good missing"
        );
    }
}
