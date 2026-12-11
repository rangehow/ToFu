//! Behavioural crash-consistency tests for the durable metadata stores owned by
//! `tofu-project`: the landing queue intents, workspace bindings, the
//! path-verification cache and the append-only discovery journal.
//!
//! Every test injects the damage a crash actually produces (a document
//! truncated at a byte boundary, a zero-length file, a half-written JSON
//! document, an orphan temporary from an interrupted publication, two writers
//! racing) and then asserts the *state the subsystem serves*: the exact record
//! set, the quarantined evidence, and the structured diagnostic. No test
//! asserts that some code merely exists.

use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tofu_project::landing_ops_core::{mq_atomic_write, mq_read_doc};
use tofu_project::workspace_meta::{
    binding_read, binding_record_path, binding_write, disc_journal_load, vi_publish_cache,
    vi_read_cache,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tofu-state-crash-{label}-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir_all(&dir).expect("scratch directory");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", SEQ.fetch_add(1, Ordering::Relaxed))
}

/// The exact set of landing intents a queue document holds.
fn intents(doc: &Value) -> Vec<String> {
    let mut branches: Vec<String> = doc["records"]
        .as_object()
        .expect("the landing queue document holds a records object")
        .keys()
        .cloned()
        .collect();
    branches.sort();
    branches
}

fn queue_doc(branches: &[&str]) -> Value {
    let mut records = Map::new();
    for branch in branches {
        records.insert(
            (*branch).to_owned(),
            json!({
                "branch": branch,
                "owner": "owner-a",
                "ownerUserId": 1,
                "state": "ready",
                "source": "source-sha",
                "target": "main",
                "targetCommit": "target-sha",
            }),
        );
    }
    json!({
        "version": 1,
        "targetRef": "refs/heads/main",
        "targetCheckout": "/integration",
        "records": Value::Object(records),
    })
}

fn entries_named(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read the store directory")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().contains(needle))
                .unwrap_or(false)
        })
        .collect();
    found.sort();
    found
}

fn diagnostics(store: &Path) -> Vec<Value> {
    tofu_project::state_file::recovery_records(store)
}

fn write_raw(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).expect("write raw fixture bytes");
}

#[test]
fn landing_queue_survives_a_document_truncated_at_every_boundary() {
    let scratch = Scratch::new("queue-truncate");
    let store = scratch.join("tofu-merge-queue.json");
    let complete = queue_doc(&["alpha", "beta"]);
    mq_atomic_write(store.to_str().unwrap(), &complete).unwrap();
    let bytes = fs::read(&store).unwrap();

    // Three truncation points, including the last byte: each one is what an
    // interrupted non-atomic writer leaves behind.
    for (index, cut) in [bytes.len() / 3, bytes.len() / 2, bytes.len() - 1]
        .into_iter()
        .enumerate()
    {
        write_raw(&store, &bytes[..cut]);
        let recovered = mq_read_doc(store.to_str().unwrap())
            .unwrap_or_else(|error| panic!("truncation {index} panicked or failed: {error}"));
        assert_eq!(
            intents(&recovered),
            vec!["alpha", "beta"],
            "truncation {index} at byte {cut} of {}",
            bytes.len()
        );

        // Evidence is preserved, never deleted.
        let quarantined = entries_named(scratch.path(), ".corrupt-");
        assert_eq!(
            quarantined.len(),
            index + 1,
            "every damaged document is kept: {:?}",
            fs::read_dir(scratch.path())
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        );

        // The primary is restored so the next read is clean.
        let restored = mq_read_doc(store.to_str().unwrap()).unwrap();
        assert_eq!(intents(&restored), vec!["alpha", "beta"]);
        assert_eq!(diagnostics(&store).len(), index + 1);
    }

    // Restoring never loses the newest successful publication.
    let diagnostic = diagnostics(&store);
    assert_eq!(diagnostic[0]["event"], "state.recovered");
    assert_eq!(diagnostic[0]["kind"], "merge-queue");
    assert_eq!(diagnostic[0]["restored"], "last-known-good");
}

#[test]
fn landing_queue_treats_zero_length_and_non_json_documents_as_damage() {
    for (label, damage) in [
        ("zero-length", b"".to_vec()),
        (
            "half-written",
            b"{\"version\": 1, \"records\": {\"alpha\":".to_vec(),
        ),
        ("not-json", b"\0\0\0\0".to_vec()),
        ("unknown-shape", b"[1, 2, 3]".to_vec()),
    ] {
        let scratch = Scratch::new(&format!("queue-{label}"));
        let store = scratch.join("tofu-merge-queue.json");
        mq_atomic_write(store.to_str().unwrap(), &queue_doc(&["alpha"])).unwrap();
        write_raw(&store, &damage);

        let recovered = mq_read_doc(store.to_str().unwrap())
            .unwrap_or_else(|error| panic!("{label} must not fail the read: {error}"));
        assert_eq!(intents(&recovered), vec!["alpha"], "{label}");

        let quarantined = entries_named(scratch.path(), ".corrupt-");
        assert_eq!(quarantined.len(), 1, "{label}");
        assert_eq!(
            fs::read(&quarantined[0]).unwrap(),
            damage,
            "{label} must preserve the damaged bytes byte for byte"
        );
    }
}

#[test]
fn landing_queue_without_a_last_known_good_copy_serves_an_empty_but_valid_document() {
    let scratch = Scratch::new("queue-no-lkg");
    let store = scratch.join("tofu-merge-queue.json");
    // A document that was never published through the store, so no trusted copy
    // exists: the queue must degrade to an empty valid state, not an error.
    write_raw(&store, b"{\"version\": 1, \"records\": {\"alpha\": {\"bra");

    let recovered = mq_read_doc(store.to_str().unwrap()).expect("an empty state, not an error");
    assert!(intents(&recovered).is_empty());
    assert_eq!(recovered["version"], json!(1));
    assert_eq!(
        diagnostics(&store)
            .first()
            .map(|line| line["restored"].clone()),
        Some(json!("empty"))
    );
    assert_eq!(entries_named(scratch.path(), ".corrupt-").len(), 1);
}

#[test]
fn landing_queue_ignores_the_orphan_temporary_of_an_interrupted_publication() {
    let scratch = Scratch::new("queue-orphan-temp");
    let store = scratch.join("tofu-merge-queue.json");
    mq_atomic_store(&store, &queue_doc(&["alpha"]));

    // The residue of a writer that died after writing its private temporary and
    // before the rename: the primary is untouched.
    write_raw(
        &scratch.join(".tofu-merge-queue.json.1234-1-99.tmp"),
        b"{\"version\": 1, \"records\": {\"ghost\": {\"branch\": \"gho",
    );

    let recovered = mq_read_doc(store.to_str().unwrap()).unwrap();
    assert_eq!(intents(&recovered), vec!["alpha"]);

    // A later publication is authoritative and the stale temporary is ignored.
    mq_atomic_write(store.to_str().unwrap(), &queue_doc(&["alpha", "gamma"])).unwrap();
    assert_eq!(
        intents(&mq_read_doc(store.to_str().unwrap()).unwrap()),
        vec!["alpha", "gamma"]
    );
    assert!(entries_named(scratch.path(), ".corrupt-").is_empty());
    assert_eq!(diagnostics(&store).len(), 0);
}

fn mq_atomic_store(store: &Path, doc: &Value) {
    mq_atomic_write(store.to_str().unwrap(), doc).expect("publish the queue document");
}

#[test]
fn concurrent_landing_queue_writers_never_expose_a_partial_document() {
    let scratch = Scratch::new("queue-concurrent");
    let store = Arc::new(scratch.join("tofu-merge-queue.json"));
    mq_atomic_store(&store, &queue_doc(&["alpha"]));

    let mut writers = Vec::new();
    for writer in 0..6 {
        let store = Arc::clone(&store);
        writers.push(std::thread::spawn(move || {
            let owned = [
                format!("writer{writer}-one"),
                format!("writer{writer}-two"),
                format!("writer{writer}-three"),
            ];
            let branches: Vec<&str> = owned.iter().map(String::as_str).collect();
            for _ in 0..8 {
                let document = queue_doc(&branches);
                mq_atomic_write(store.to_str().unwrap(), &document).expect("a writer succeeds");
                // Every observation is one complete document of a single writer.
                let observed = mq_read_doc(store.to_str().unwrap()).expect("a readable document");
                let branches = intents(&observed);
                assert_eq!(branches.len(), 3, "a partial document was observed");
                let prefix = branches[0].split('-').next().unwrap().to_owned();
                assert!(
                    branches.iter().all(|branch| branch.starts_with(&prefix)),
                    "records from different writers were mixed: {branches:?}"
                );
            }
        }));
    }
    for writer in writers {
        writer.join().expect("a writer thread must not panic");
    }

    let final_doc = mq_read_doc(store.to_str().unwrap()).unwrap();
    assert_eq!(intents(&final_doc).len(), 3);
    // No temporary, no quarantined document: nothing was ever damaged.
    assert!(entries_named(scratch.path(), ".tmp").is_empty());
    assert!(entries_named(scratch.path(), ".corrupt-").is_empty());

    // Each unexpected-content read above would have needed a recovery; there is
    // none, so the store never served damaged state.
    assert_eq!(diagnostics(&store).len(), 0);
}

/// A checkout with a plain `.git` directory: enough for the binding store.
fn checkout(scratch: &Scratch, name: &str) -> PathBuf {
    let repo = scratch.join(name);
    fs::create_dir_all(repo.join(".git")).unwrap();
    repo
}

#[test]
fn workspace_binding_recovers_the_last_known_good_record_after_damage() {
    let scratch = Scratch::new("binding");
    let repo = checkout(&scratch, "repo");
    let work = scratch.join("work");
    fs::create_dir_all(&work).unwrap();
    let canonical = repo.to_str().unwrap().to_owned();
    let root = work.to_str().unwrap().to_owned();

    let path = binding_write(&canonical, "conversation-a", &root, "main", 7, 1, None)
        .expect("write a binding");
    let expected = binding_read(&canonical, "conversation-a", None).expect("read the binding");
    assert_eq!(expected["root"], json!(root));

    let bytes = fs::read(&path).unwrap();
    for (index, cut) in [bytes.len() / 2, bytes.len() - 1].into_iter().enumerate() {
        write_raw(Path::new(&path), &bytes[..cut]);
        let recovered = binding_read(&canonical, "conversation-a", None)
            .unwrap_or_else(|| panic!("truncation {index} must keep the binding"));
        assert_eq!(recovered["root"], json!(root), "truncation {index}");
        assert_eq!(recovered["conversation"], json!("conversation-a"));
        assert_eq!(recovered["user_id"], json!(7));
        assert_eq!(
            entries_named(scratch.path(), ".corrupt-").len()
                + entries_named(&repo.join(".git/tofu-workspaces"), ".corrupt-").len(),
            index + 1
        );
    }

    // A zero-length record is damage too, and the diagnostic names the store.
    write_raw(Path::new(&path), b"");
    let recovered = binding_read(&canonical, "conversation-a", None).expect("binding survives");
    assert_eq!(recovered["root"], json!(root));
    let diagnostics = diagnostics(Path::new(&path));
    assert_eq!(diagnostics.len(), 3);
    assert_eq!(diagnostics[2]["kind"], "workspace-binding");
    assert_eq!(diagnostics[2]["restored"], "last-known-good");
}

#[test]
fn a_damaged_binding_without_trusted_copy_is_absent_instead_of_fatal() {
    let scratch = Scratch::new("binding-empty");
    let repo = checkout(&scratch, "repo");
    let work = scratch.join("work");
    fs::create_dir_all(&work).unwrap();
    let canonical = repo.to_str().unwrap().to_owned();
    let path = binding_record_path(&canonical, "conversation-b", None).unwrap();
    fs::create_dir_all(Path::new(&path).parent().unwrap()).unwrap();
    write_raw(Path::new(&path), b"{\"version\": 1, \"conversation\":");

    assert!(
        binding_read(&canonical, "conversation-b", None).is_none(),
        "an unrecoverable binding must read as absent, never panic"
    );
    assert_eq!(
        entries_named(Path::new(&path).parent().unwrap(), ".corrupt-").len(),
        1
    );
    assert_eq!(diagnostics(Path::new(&path))[0]["restored"], json!("empty"));
}

#[test]
fn path_verification_cache_recovers_its_entries_and_degrades_to_empty() {
    let scratch = Scratch::new("vi-cache");
    let store = scratch.join("vi.json");
    let entries = json!({"src/lib.rs": {"blob": "abc", "refs": ["HEAD"]}});
    let mut payload = Map::new();
    payload.insert("version".into(), json!(1));
    payload.insert("extractor".into(), json!("rust"));
    payload.insert("entries".into(), entries.clone());
    let payload = Value::Object(payload);
    // Publish through the store so a trusted copy exists (the cache keeps its
    // checksum, which the reader validates).
    let published = vi_publish_cache(store.to_str().unwrap(), &payload_with_checksum(&payload));
    assert_eq!(published, "", "the cache publishes cleanly");
    assert_eq!(
        vi_read_cache(store.to_str().unwrap(), "rust")
            .get("src/lib.rs")
            .cloned(),
        Some(json!({"blob": "abc", "refs": ["HEAD"]}))
    );

    let bytes = fs::read(&store).unwrap();
    write_raw(&store, &bytes[..bytes.len() / 2]);
    let recovered = vi_read_cache(store.to_str().unwrap(), "rust");
    assert_eq!(
        recovered.get("src/lib.rs").cloned(),
        Some(json!({"blob": "abc", "refs": ["HEAD"]})),
        "the cache is served from its last known good copy"
    );
    assert_eq!(entries_named(scratch.path(), ".corrupt-").len(), 1);

    // With no trusted copy either, the cache is simply empty: derived data must
    // never turn a damaged file into a failure.
    write_raw(&store, b"\0\0");
    fs::remove_file(tofu_project::state_file::last_good_path(&store)).unwrap();
    assert!(vi_read_cache(store.to_str().unwrap(), "rust").is_empty());
    assert_eq!(entries_named(scratch.path(), ".corrupt-").len(), 2);
}

/// The reader validates the entries checksum, so the fixture must carry it.
fn payload_with_checksum(payload: &Value) -> Value {
    let mut payload = payload.as_object().cloned().unwrap();
    let entries = payload.get("entries").cloned().unwrap();
    payload.insert(
        "checksum".into(),
        json!(tofu_project::workspace_meta::vi_checksum(&entries)),
    );
    Value::Object(payload)
}

#[test]
fn discovery_journal_repairs_a_damaged_tail_and_keeps_every_byte() {
    let scratch = Scratch::new("journal-tail");
    let journal = scratch.join("discovery.jsonl");
    let header = json!({"v": 1, "root": "/repo"});
    let alpha = json!({"k": "directory", "d": "alpha"});
    let beta = json!({"k": "directory", "d": "beta"});
    let gamma = json!({"k": "directory", "d": "gamma"});
    let body = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        header, alpha, beta, "{\"k\": \"directory\", \"d\": \"half-writ", gamma
    );
    write_raw(&journal, body.as_bytes());

    let records = disc_journal_load(journal.to_str().unwrap(), &header).unwrap();
    let mut names: Vec<&str> = records
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["alpha", "beta"],
        "records before the damage stay authoritative"
    );

    // The damaged region is preserved verbatim, including the record that was
    // written after the half-written line.
    let quarantined = entries_named(scratch.path(), ".corrupt-");
    assert_eq!(quarantined.len(), 1);
    assert_eq!(fs::read(&quarantined[0]).unwrap(), body.as_bytes());

    // The journal is repaired in place: the valid prefix remains, and appending
    // continues to work.
    let repaired = fs::read_to_string(&journal).unwrap();
    assert!(repaired.starts_with(&format!("{header}\n{alpha}\n{beta}\n")));
    assert!(repaired.ends_with('\n'));
    let diagnostic = diagnostics(&journal);
    assert_eq!(diagnostic[0]["kind"], "discovery-journal");
    assert_eq!(diagnostic[0]["restored"], "valid-prefix");
}

#[test]
fn an_empty_discovery_journal_is_fresh_not_damaged() {
    let scratch = Scratch::new("journal-empty");
    let journal = scratch.join("discovery.jsonl");
    write_raw(&journal, b"");

    let records = disc_journal_load(journal.to_str().unwrap(), &json!({"v": 1})).unwrap();
    assert!(records.as_object().unwrap().is_empty());
    assert!(
        journal.exists(),
        "a fresh journal stays where the next append expects it"
    );
    assert!(entries_named(scratch.path(), ".corrupt-").is_empty());
    assert_eq!(diagnostics(&journal).len(), 0);
}

#[test]
fn discovery_journal_with_a_foreign_header_is_quarantined_not_deleted() {
    let scratch = Scratch::new("journal-header");
    let journal = scratch.join("discovery.jsonl");
    let foreign = json!({"v": 9, "root": "/other"});
    let body = format!("{}\n{}\n", foreign, json!({"k": "directory", "d": "alpha"}));
    write_raw(&journal, body.as_bytes());

    let records = disc_journal_load(journal.to_str().unwrap(), &json!({"v": 1})).unwrap();
    assert!(records.as_object().unwrap().is_empty());
    assert!(
        !journal.exists(),
        "the foreign journal is moved aside, not left in place"
    );
    let quarantined = entries_named(scratch.path(), ".corrupt-");
    assert_eq!(quarantined.len(), 1);
    assert_eq!(
        fs::read(&quarantined[0]).unwrap(),
        body.as_bytes(),
        "the only copy of the foreign journal is preserved"
    );
    assert_eq!(diagnostics(&journal)[0]["restored"], json!("empty"));
}

#[test]
fn discovery_journal_with_a_truncated_final_line_is_repaired_without_loss() {
    let scratch = Scratch::new("journal-truncate");
    let journal = scratch.join("discovery.jsonl");
    let header = json!({"v": 1});
    let alpha = json!({"k": "project", "d": "alpha"});
    // No trailing newline: the last record is a torn write.
    write_raw(
        &journal,
        format!("{header}\n{alpha}\n{{\"k\": \"proj").as_bytes(),
    );

    let records = disc_journal_load(journal.to_str().unwrap(), &header).unwrap();
    assert_eq!(
        records.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["alpha"]
    );
    assert_eq!(
        fs::read_to_string(&journal).unwrap(),
        format!("{header}\n{alpha}\n")
    );
    assert_eq!(entries_named(scratch.path(), ".corrupt-").len(), 1);
}
