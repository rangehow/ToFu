use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_sql_authority::lease::ProjectLease;

const AUTHORITY: &str = "79b0a09e-ec04-4d52-ad7c-ca3d06b59369";

fn fixture(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    tofu_sql_authority::maintenance::init_sqlite(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute("INSERT INTO storage_meta VALUES ('authority_uuid', ?1)", [AUTHORITY]).unwrap();
    path
}

fn preflight(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args(["preflight-import-source", "--db"])
        .arg(path)
        .arg("--json")
        .output()
        .unwrap()
}

fn record_witness(path: &Path, namespace: &str, key: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args(["preflight-import-source", "--db"])
        .arg(path)
        .args(["--record-namespace", namespace, "--record-key", key, "--json"])
        .output()
        .unwrap()
}

fn conversation_witness(path: &Path, id: &str, owner: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args(["preflight-import-source", "--db"])
        .arg(path)
        .args(["--conversation-id", id, "--conversation-owner-id", owner, "--json"])
        .output()
        .unwrap()
}

#[test]
fn conversation_witness_requires_the_persisted_owner_and_keeps_the_raw_v29_row() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "conversations.sqlite");
    let connection = Connection::open(&path).unwrap();
    let settings = "{ \"z\": \"💡\", \"a\": 1.00 }\n";
    connection
        .execute(
            "INSERT INTO storage_conversations
          (id,user_id,title,settings_json,created_at_ms,updated_at_ms,rev)
          VALUES ('conv-owner-11',11,'first',?1,15,21,9),
                 ('conv-owner-12',12,'second',?2,16,23,8)",
            rusqlite::params![settings.as_bytes(), settings],
        )
        .unwrap();
    drop(connection);
    let before = fs::read(&path).unwrap();
    let preflight_report: Value = serde_json::from_slice(&preflight(&path).stdout).unwrap();
    for (id, owner, title, created, updated, revision) in
        [("conv-owner-11", 11, "first", 15, 21, 9), ("conv-owner-12", 12, "second", 16, 23, 8)]
    {
        let output = conversation_witness(&path, id, &owner.to_string());
        assert!(output.status.success(), "{output:?}");
        let mut report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let witness = report.as_object_mut().unwrap().remove("conversation").unwrap();
        assert_eq!(
            witness,
            serde_json::json!({
                "id": id, "user_id": owner, "title": title, "settings_json": settings,
                "created_at_ms": created, "updated_at_ms": updated, "rev": revision,
            })
        );
        assert_eq!(report, preflight_report);
    }
    for (id, owner) in [("conv-owner-11", "12"), ("conv-owner-12", "11"), ("missing", "11")] {
        let output = conversation_witness(&path, id, owner);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"], "FileNotFoundError");
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!path.with_extension("sqlite-wal").exists());
    assert!(!path.with_extension("sqlite-shm").exists());
}

#[test]
fn turn_witness_requires_the_stored_owner_and_preserves_projection_offset() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "turns.sqlite");
    let connection = Connection::open(&path).unwrap();
    let projection = "{ \"content\": \"source 💡\", \"n\": 1.00 }\n";
    let settlement = "{ \"outcome\": \"complete\" }\n";
    connection
        .execute_batch("INSERT INTO storage_conversations (id, user_id) VALUES ('owned-11', 11), ('owned-12', 12);")
        .unwrap();
    connection
        .execute(
            "INSERT INTO storage_conversation_turns (
             turn_id,conversation_id,user_id,ordinal,actor,kind,status,
             projection_json,projection_revision,model_context_display_offset,settlement_json,created_at,updated_at)
         VALUES ('turn-11','owned-11',11,0,'human','input','completed',?1,5,2,?2,40,90),
                ('turn-12','owned-12',12,0,'human','input','completed',?2,0,0,?2,41,91)",
            rusqlite::params![projection.as_bytes(), settlement],
        )
        .unwrap();
    drop(connection);
    let before = fs::read(&path).unwrap();
    let ask = |id: &str, owner: &str| {
        Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
            .args(["preflight-import-source", "--db"])
            .arg(&path)
            .args(["--turn-id", id, "--turn-owner-id", owner, "--json"])
            .output()
            .unwrap()
    };
    let output = ask("turn-11", "11");
    assert!(output.status.success(), "{output:?}");
    let mut witness: Value = serde_json::from_slice(&output.stdout).unwrap();
    let turn = witness.as_object_mut().unwrap().remove("turn").unwrap();
    assert_eq!(
        turn,
        serde_json::json!({
            "turn_id": "turn-11", "conversation_id": "owned-11", "user_id": 11,
            "presentation_id": "", "lane_id": "main", "parent_turn_id": null, "ordinal": 0,
            "actor": "human", "kind": "input", "run_id": "", "status": "completed",
            "current_attempt_id": null, "projection_json": projection, "projection_revision": 5,
            "model_context_display_offset": 2, "settlement_json": settlement, "created_at": 40, "updated_at": 90,
        })
    );
    assert_eq!(witness, serde_json::from_slice::<Value>(&preflight(&path).stdout).unwrap());
    let other: Value = serde_json::from_slice(&ask("turn-12", "12").stdout).unwrap();
    assert_eq!(other["turn"]["projection_json"], settlement);
    assert_eq!(other["sourceSha256"], witness["sourceSha256"]);
    for (id, owner) in [("turn-11", "12"), ("turn-12", "11"), ("missing", "11")] {
        let output = ask(id, owner);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"], "FileNotFoundError");
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!path.with_extension("sqlite-wal").exists());
    assert!(!path.with_extension("sqlite-shm").exists());
}

#[test]
fn record_witness_preserves_text_and_blob_json_with_the_preflight_fingerprint() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let connection = Connection::open(&path).unwrap();
    let raw = "{ \"emoji\": \"💡\", \"n\": 1.00, \"duplicate\": 1, \"duplicate\": 2 }\n";
    connection
        .execute(
            "INSERT INTO storage_records VALUES ('prefs', 'text', ?1, 41, 501), ('prefs', 'blob', ?2, 52, 602)",
            rusqlite::params![raw, raw.as_bytes()],
        )
        .unwrap();
    drop(connection);
    let before = fs::read(&path).unwrap();
    let plain = preflight(&path);
    assert!(plain.status.success(), "{plain:?}");
    let plain: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain.get("record").is_none());
    for (key, version, updated_at_ms) in [("text", 41, 501), ("blob", 52, 602)] {
        let output = record_witness(&path, "prefs", key);
        assert!(output.status.success(), "{output:?}");
        let mut report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let witness = report.as_object_mut().unwrap().remove("record").unwrap();
        assert_eq!(
            witness,
            serde_json::json!({
                "namespace": "prefs", "key": key, "value_json": raw, "version": version,
                "updated_at_ms": updated_at_ms,
            })
        );
        assert_eq!(report, plain);
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!path.with_extension("sqlite-wal").exists());
    assert!(!path.with_extension("sqlite-shm").exists());
}

#[test]
fn record_witness_refuses_missing_excluded_and_invalid_rows() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "INSERT INTO storage_records VALUES
            ('task_results', 'present', '{}', 1, 1),
            ('model.continuation.v1', 'present', '{}', 1, 1),
            ('prefs', 'bad-json', 'oops', 1, 1),
            ('prefs', 'bad-version', '{}', 0, 1),
            ('prefs', 'wide', zeroblob(8388609), 1, 1);",
        )
        .unwrap();
    drop(connection);
    for (namespace, key, error_name, message) in [
        ("prefs", "absent", "FileNotFoundError", "was not found"),
        ("task_results", "present", "ValueError", "requires its domain migration adapter"),
        ("model.continuation.v1", "present", "ValueError", "requires its domain migration adapter"),
        ("prefs", "bad-json", "RuntimeError", "invalid JSON or metadata"),
        ("prefs", "bad-version", "RuntimeError", "invalid JSON or metadata"),
        ("prefs", "wide", "RuntimeError", "invalid storage, encoding or size"),
    ] {
        let output = record_witness(&path, namespace, key);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"], error_name, "{namespace}/{key}: {error}");
        assert!(error["message"].as_str().unwrap().contains(message), "{error}");
    }
}

fn refused(path: &Path, message: &str) {
    let output = preflight(path);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["ok"], false);
    assert!(error["message"].as_str().unwrap().contains(message), "{error}");
}

#[test]
fn inventory_binds_the_snapshot_without_rewriting_harmless_companions() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source ? # %.sqlite");
    let companions = [
        (path.with_file_name("source ? # %.sqlite-wal"), Vec::new()),
        (path.with_file_name("source ? # %.sqlite-shm"), b"stale WAL index bytes".to_vec()),
        (path.with_file_name("source ? # %.sqlite-journal"), vec![0; 512]),
    ];
    for (companion, bytes) in &companions {
        fs::write(companion, bytes).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["scope"], "sqlite-import-source-preflight");
    assert_eq!(report["authorityUuid"], AUTHORITY);
    assert_eq!(report["schemaVersion"], tofu_sql_authority::schema::contract().version);
    assert_eq!(report["sourceSha256"], format!("{:x}", Sha256::digest(&before)));
    assert_eq!(report["sourceBytes"], before.len());
    assert_eq!(report["legacyPlanId"], "tofu-db.offline-import.v29");
    assert!(report["tables"].as_array().unwrap().iter().any(|table| {
        table["table"] == "storage_conversations" && table["legacyDomains"].as_array().unwrap().len() >= 2
    }));
    assert_eq!(fs::read(path).unwrap(), before);
    for (companion, bytes) in companions {
        assert_eq!(fs::read(companion).unwrap(), bytes);
    }
}

#[test]
fn refuses_a_wal_only_commit_without_touching_main_wal_or_shm() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let db = Connection::open(&path).unwrap();
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let before_commit = fs::read(&path).unwrap();
    db.execute("INSERT INTO storage_meta VALUES ('wal_only_test', 'committed')", []).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before_commit, "this commit must only be in WAL");
    let wal = root.path().join("source.sqlite-wal");
    let shm = root.path().join("source.sqlite-shm");
    let wal_bytes = fs::read(&wal).unwrap();
    let shm_bytes = fs::read(&shm).unwrap();
    assert!(!wal_bytes.is_empty());
    refused(&path, "nonempty WAL");
    assert_eq!(fs::read(&path).unwrap(), before_commit);
    assert_eq!(fs::read(&wal).unwrap(), wal_bytes);
    assert_eq!(fs::read(&shm).unwrap(), shm_bytes);
    let checkpoint: (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(checkpoint, (0, 0, 0));
    let after_checkpoint = fs::read(&path).unwrap();
    assert_ne!(before_commit, after_checkpoint);
    let checkpoint_shm = fs::read(&shm).unwrap();
    assert!(fs::read(&wal).unwrap().is_empty());
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["sourceSha256"], format!("{:x}", Sha256::digest(&after_checkpoint)));
    assert_eq!(fs::read(path).unwrap(), after_checkpoint);
    assert!(fs::read(wal).unwrap().is_empty());
    assert_eq!(fs::read(shm).unwrap(), checkpoint_shm);
}

#[test]
fn distinguishes_upgrade_required_from_unknown_or_malformed_sources() {
    let root = tempfile::tempdir().unwrap();
    for (name, version, message) in [
        ("older.sqlite", "71", "upgrade a disposable copy"),
        ("newer.sqlite", "9000", "unsupported source schema version"),
        ("malformed.sqlite", "unknown", "invalid source schema version"),
    ] {
        let path = fixture(root.path(), name);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE storage_meta SET meta_value=?1 WHERE meta_key='schema_version'", [version])
            .unwrap();
        refused(&path, message);
    }
}

#[test]
fn refuses_missing_unknown_and_unmapped_schema_data() {
    let root = tempfile::tempdir().unwrap();
    for (name, change, expected) in [
        ("missing.sqlite", "DROP TABLE storage_conversation_turns", "missing table storage_conversation_turns"),
        ("incomplete.sqlite", "ALTER TABLE storage_meta RENAME COLUMN meta_value TO other", "source schema version"),
        ("no-identity.sqlite", "DELETE FROM storage_meta WHERE meta_key='authority_uuid'", "authority UUID is missing"),
        ("unknown.sqlite", "CREATE TABLE unknown_legacy_rows(value TEXT)", "unknown table unknown_legacy_rows"),
        (
            "unmapped.sqlite",
            "INSERT INTO storage_scheduled_tasks(id,user_id,name,schedule,command)
                 VALUES ('fixture',1,'fixture','* * * * *','true');
             INSERT INTO storage_scheduled_task_run_history VALUES (1,'fixture',1,'{}');",
            "populated table storage_scheduled_task_run_history",
        ),
    ] {
        let path = fixture(root.path(), name);
        Connection::open(&path).unwrap().execute_batch(change).unwrap();
        refused(&path, expected);
    }
}

#[test]
fn refuses_unsettled_attempts_and_nonmaterialized_turn_heads() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "INSERT INTO storage_conversations(id,user_id,created_at_ms,updated_at_ms) VALUES ('c',1,1,1);
         INSERT INTO storage_conversation_turns(
             turn_id,conversation_id,user_id,ordinal,actor,status,current_attempt_id,
             projection_json,projection_revision,projection_materialized_revision,created_at,updated_at
         ) VALUES ('t','c',1,1,'assistant','running','a','{}',1,0,1,1);
         INSERT INTO storage_generation_attempts(
             attempt_id,conversation_id,turn_id,command_id,task_id,operation,status,base_projection_revision,created_at
         ) VALUES ('a','c','t','cmd','conversation-attempt:a','generate','running',0,1);",
    )
    .unwrap();
    refused(&path, "unsettled");
    db.execute_batch(
        "UPDATE storage_conversation_turns SET status='completed';
         UPDATE storage_generation_attempts SET status='completed';",
    )
    .unwrap();
    refused(&path, "nonmaterialized Turn projection");
}

#[test]
fn refuses_the_live_authority_lease_without_rewriting_its_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let lease = ProjectLease::acquire(root.path(), None).unwrap();
    let lease_path = root.path().join(".storage-sidecar-lease.json");
    let lock_path = root.path().join(".storage-sidecar.lock");
    let stamp = fs::read(&lease_path).unwrap();
    let lock = fs::read(&lock_path).unwrap();
    refused(&path, "holds the project lease");
    assert_eq!(fs::read(&lease_path).unwrap(), stamp);
    assert_eq!(fs::read(&lock_path).unwrap(), lock);
    drop(lease);
    let stopped_stamp = fs::read(&lease_path).unwrap();
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(lease_path).unwrap(), stopped_stamp);
    assert_eq!(fs::read(lock_path).unwrap(), lock);
}
